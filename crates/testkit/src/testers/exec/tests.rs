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

use ahash::AHashSet;
use nautilus_common::{
    actor::DataActor,
    cache::Cache,
    clock::{Clock, VirtualClock},
    config::ConfigError,
    messages::{
        data::{DataCommand, UnsubscribeCommand},
        execution::{ModifyOrder, SubmitOrder, TradingCommand},
    },
    msgbus::{
        self, MessagingSwitchboard,
        stubs::{TypedIntoMessageSavingHandler, get_typed_into_message_saving_handler},
    },
};
use nautilus_core::{Params, UUID4, UnixNanos};
use nautilus_model::{
    data::{
        IndexPriceUpdate, MarkPriceUpdate, OrderBookDeltas, QuoteTick, TradeTick,
        stubs::{OrderBookDeltaTestBuilder, stub_bar},
    },
    enums::{
        AggressorSide, BookType, ContingencyType, OmsType, OrderSide, OrderStatus, OrderType,
        TimeInForce, TrailingOffsetType, TriggerType,
    },
    events::{
        OrderAccepted, OrderEventAny, OrderRejected,
        order::spec::{
            OrderAcceptedSpec, OrderCancelRejectedSpec, OrderCanceledSpec, OrderExpiredSpec,
            OrderFilledSpec, OrderPendingCancelSpec, OrderRejectedSpec, OrderUpdatedSpec,
        },
    },
    identifiers::{
        AccountId, ClientId, ClientOrderId, InstrumentId, PositionId, StrategyId, TradeId,
        TraderId, VenueOrderId,
    },
    instruments::{
        Instrument, InstrumentAny,
        stubs::{binary_option, crypto_option_btc_deribit, crypto_perpetual_ethusdt},
        tick_scheme::SIGNIFICANT_FIGURES_TICK_SCHEME_NAME,
    },
    orderbook::OrderBook,
    orders::{LimitOrder, Order, OrderAny, stubs::OrderFilledTestBuilder},
    position::Position,
    stubs::TestDefault,
    types::{Price, Quantity},
};
use nautilus_portfolio::portfolio::Portfolio;
use nautilus_trading::Strategy;
use rstest::*;
use rust_decimal::Decimal;
use ustr::Ustr;

use super::*;
use crate::testers::exec::strategy::LimitOrderMaintenanceState;

/// Register an `ExecTester` with all required components.
/// This gives the tester access to `OrderFactory` for actual order creation.
fn register_exec_tester(tester: &mut ExecTester, cache: Rc<RefCell<Cache>>) {
    let trader_id = TraderId::from("TRADER-001");
    let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::new()));
    let portfolio = Rc::new(RefCell::new(Portfolio::new(
        clock.clone(),
        cache.clone(),
        None,
    )));

    tester
        .core
        .register(trader_id, clock, cache, portfolio)
        .unwrap();
}

/// Create a cache with the test instrument pre-loaded.
fn create_cache_with_instrument(instrument: &InstrumentAny) -> Rc<RefCell<Cache>> {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let _ = cache.borrow_mut().add_instrument(instrument.clone());
    cache
}

#[fixture]
fn config() -> ExecTesterConfig {
    ExecTesterConfig::new(
        StrategyId::from("EXEC_TESTER-001"),
        InstrumentId::from("ETHUSDT-PERP.BINANCE"),
        ClientId::new("BINANCE"),
        Quantity::from("0.001"),
    )
}

#[fixture]
fn instrument() -> InstrumentAny {
    InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt())
}

#[fixture]
fn instrument_unbounded() -> InstrumentAny {
    let mut perpetual = crypto_perpetual_ethusdt();
    perpetual.min_price = None;
    perpetual.max_price = None;
    perpetual.price_precision = 4;
    perpetual.price_increment = Price::from("0.0001");
    InstrumentAny::CryptoPerpetual(perpetual)
}

fn create_initialized_limit_order() -> OrderAny {
    OrderAny::Limit(LimitOrder::test_default())
}

fn quote_for(instrument_id: InstrumentId) -> QuoteTick {
    QuoteTick::new(
        instrument_id,
        Price::from("3000.0"),
        Price::from("3000.5"),
        Quantity::from("1.0"),
        Quantity::from("1.0"),
        UnixNanos::default(),
        UnixNanos::default(),
    )
}

#[rstest]
fn test_config_creation(config: ExecTesterConfig) {
    assert_eq!(
        config.base.strategy_id,
        Some(StrategyId::from("EXEC_TESTER-001"))
    );
    assert_eq!(
        config.instrument_id,
        InstrumentId::from("ETHUSDT-PERP.BINANCE")
    );
    assert_eq!(config.client_id, Some(ClientId::new("BINANCE")));
    assert_eq!(config.order_qty, Quantity::from("0.001"));
    assert!(config.subscribe_quotes);
    assert!(config.subscribe_trades);
    assert!(!config.subscribe_book);
    assert!(config.enable_limit_buys);
    assert!(config.enable_limit_sells);
    assert!(!config.enable_stop_buys);
    assert!(!config.enable_stop_sells);
    assert_eq!(config.tob_offset_ticks, 500);
}

#[rstest]
fn test_external_order_instrument_ids_reflect_runtime_update(mut config: ExecTesterConfig) {
    let strategy_id = StrategyId::from("EXEC_TESTER-001");
    let initial_instrument_id = InstrumentId::from("AUD/USD.SIM");
    let updated_instrument_id = InstrumentId::from("EUR/USD.SIM");
    config.base.external_order_instrument_ids = Some(vec![initial_instrument_id]);
    let cache = Rc::new(RefCell::new(Cache::default()));
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache.clone());
    cache
        .borrow_mut()
        .register_external_order_claims(strategy_id, &[initial_instrument_id])
        .unwrap();

    tester
        .set_external_order_instrument_ids(vec![updated_instrument_id])
        .unwrap();

    assert_eq!(
        tester.external_order_instrument_ids(),
        Some(vec![updated_instrument_id])
    );
    assert_eq!(
        cache.borrow().external_order_claim(&initial_instrument_id),
        None
    );
    assert_eq!(
        cache.borrow().external_order_claim(&updated_instrument_id),
        Some(strategy_id)
    );
}

#[rstest]
fn test_config_default() {
    let config = ExecTesterConfig::default();

    assert!(config.base.strategy_id.is_none());
    assert!(config.subscribe_quotes);
    assert!(config.subscribe_trades);
    assert!(config.enable_limit_buys);
    assert!(config.enable_limit_sells);
    assert!(config.cancel_orders_on_stop);
    assert!(config.close_positions_on_stop);
    assert!(config.close_positions_qty_precision.is_none());
    assert!(config.close_positions_time_in_force.is_none());
    assert!(!config.use_batch_cancel_on_stop);
    assert!(!config.trigger_limit_order_maintenance_once);
}

#[rstest]
fn test_config_with_stop_orders(mut config: ExecTesterConfig) {
    config.enable_stop_buys = true;
    config.enable_stop_sells = true;
    config.stop_order_type = OrderType::StopLimit;
    config.stop_offset_ticks = 200;
    config.stop_limit_offset_ticks = Some(50);

    let tester = ExecTester::new(config);

    assert!(tester.config.enable_stop_buys);
    assert!(tester.config.enable_stop_sells);
    assert_eq!(tester.config.stop_order_type, OrderType::StopLimit);
    assert_eq!(tester.config.stop_offset_ticks, 200);
    assert_eq!(tester.config.stop_limit_offset_ticks, Some(50));
}

#[rstest]
fn test_config_with_batch_cancel() {
    let config = ExecTesterConfig::builder()
        .use_batch_cancel_on_stop(true)
        .build()
        .unwrap();
    assert!(config.use_batch_cancel_on_stop);
}

#[rstest]
fn test_config_with_order_maintenance(mut config: ExecTesterConfig) {
    config.modify_orders_to_maintain_tob_offset = true;
    config.cancel_replace_orders_to_maintain_tob_offset = false;

    let tester = ExecTester::new(config);

    assert!(tester.config.modify_orders_to_maintain_tob_offset);
    assert!(!tester.config.cancel_replace_orders_to_maintain_tob_offset);
}

#[rstest]
fn test_config_with_dry_run(mut config: ExecTesterConfig) {
    config.dry_run = true;

    let tester = ExecTester::new(config);

    assert!(tester.config.dry_run);
}

#[rstest]
fn test_config_with_position_opening(mut config: ExecTesterConfig) {
    config.open_position_on_start_qty = Some(Decimal::from(1));
    config.open_position_time_in_force = TimeInForce::Ioc;

    let tester = ExecTester::new(config);

    assert_eq!(
        tester.config.open_position_on_start_qty,
        Some(Decimal::from(1))
    );
    assert!(!tester.config.open_position_on_first_quote);
    assert_eq!(tester.pending_open_position_qty, Some(Decimal::from(1)));
    assert_eq!(tester.config.open_position_time_in_force, TimeInForce::Ioc);
}

#[rstest]
fn test_config_with_close_positions_time_in_force_builder() {
    let config = ExecTesterConfig::builder()
        .close_positions_time_in_force(TimeInForce::Ioc)
        .build()
        .unwrap();

    assert_eq!(config.close_positions_time_in_force, Some(TimeInForce::Ioc));
}

#[rstest]
fn test_config_with_all_stop_order_types(mut config: ExecTesterConfig) {
    // Test STOP_MARKET
    config.stop_order_type = OrderType::StopMarket;
    assert_eq!(config.stop_order_type, OrderType::StopMarket);

    // Test STOP_LIMIT
    config.stop_order_type = OrderType::StopLimit;
    assert_eq!(config.stop_order_type, OrderType::StopLimit);

    // Test MARKET_IF_TOUCHED
    config.stop_order_type = OrderType::MarketIfTouched;
    assert_eq!(config.stop_order_type, OrderType::MarketIfTouched);

    // Test LIMIT_IF_TOUCHED
    config.stop_order_type = OrderType::LimitIfTouched;
    assert_eq!(config.stop_order_type, OrderType::LimitIfTouched);
}

#[rstest]
fn test_exec_tester_creation(config: ExecTesterConfig) {
    let tester = ExecTester::new(config);

    assert!(tester.instrument.is_none());
    assert!(tester.price_offset.is_none());
    assert!(tester.buy_order.is_none());
    assert!(tester.sell_order.is_none());
    assert!(tester.buy_stop_order.is_none());
    assert!(tester.sell_stop_order.is_none());
    assert!(tester.pending_open_position_qty.is_none());
    assert!(!tester.modify_rejected_attempted);
    assert!(!tester.buy_stop_cancel_replace_attempted);
    assert!(!tester.sell_stop_cancel_replace_attempted);
    assert_eq!(
        tester.buy_limit_maintenance_state,
        LimitOrderMaintenanceState::Disabled,
    );
    assert_eq!(
        tester.sell_limit_maintenance_state,
        LimitOrderMaintenanceState::Disabled,
    );
}

#[rstest]
fn test_get_price_offset(config: ExecTesterConfig, instrument: InstrumentAny) {
    let tester = ExecTester::new(config);

    let offset_ticks = tester.get_price_offset(&instrument);

    assert_eq!(offset_ticks, 500);
}

#[rstest]
fn test_get_price_offset_different_ticks(instrument: InstrumentAny) {
    let config = ExecTesterConfig {
        tob_offset_ticks: 100,
        ..Default::default()
    };

    let tester = ExecTester::new(config);

    let offset_ticks = tester.get_price_offset(&instrument);

    assert_eq!(offset_ticks, 100);
}

#[rstest]
fn test_get_price_offset_single_tick(instrument: InstrumentAny) {
    let config = ExecTesterConfig {
        tob_offset_ticks: 1,
        ..Default::default()
    };

    let tester = ExecTester::new(config);

    let offset_ticks = tester.get_price_offset(&instrument);

    assert_eq!(offset_ticks, 1);
}

#[rstest]
fn test_is_order_active_initialized() {
    let order = create_initialized_limit_order();

    assert!(ExecTester::is_order_active(&order));
    assert_eq!(order.status(), OrderStatus::Initialized);
}

#[rstest]
fn test_get_order_trigger_price_limit_order_returns_none() {
    let order = create_initialized_limit_order();

    assert!(ExecTester::get_order_trigger_price(&order).is_none());
}

#[rstest]
fn test_open_position_on_start_waits_for_first_quote(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
) {
    config.instrument_id = instrument.id();
    config.open_position_on_start_qty = Some(Decimal::from(1));
    config.open_position_on_first_quote = true;
    config.enable_limit_buys = false;
    config.enable_limit_sells = false;
    config.subscribe_quotes = true;
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache);

    tester.on_instrument(&instrument).unwrap();
    assert_eq!(tester.pending_open_position_qty, Some(Decimal::from(1)));

    let quote = quote_for(tester.config.instrument_id);
    tester.on_quote(&quote).unwrap();
    assert!(tester.pending_open_position_qty.is_none());
}

#[rstest]
fn test_open_position_on_start_submits_market_order_after_first_quote(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
) {
    config.instrument_id = instrument.id();
    config.open_position_on_start_qty = Some(Decimal::from(1));
    config.open_position_on_first_quote = true;
    config.open_position_time_in_force = TimeInForce::Ioc;
    config.enable_limit_buys = false;
    config.enable_limit_sells = false;
    config.subscribe_quotes = true;
    let expected_qty = instrument.make_qty(1.0, None);
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache);
    let risk_saver = capture_risk_commands();

    tester.on_instrument(&instrument).unwrap();
    assert!(submit_orders(&risk_saver).is_empty());

    let quote = quote_for(tester.config.instrument_id);
    tester.on_quote(&quote).unwrap();

    let submits = submit_orders(&risk_saver);
    assert_eq!(submits.len(), 1, "expected one SubmitOrder");
    let init = &submits[0].order_init;
    assert!(tester.pending_open_position_qty.is_none());
    assert_eq!(init.order_type, OrderType::Market);
    assert_eq!(init.order_side, OrderSide::Buy);
    assert_eq!(init.quantity, expected_qty);
    assert_eq!(init.time_in_force, TimeInForce::Ioc);
}

#[rstest]
#[case(false)]
#[case(true)]
fn test_open_position_on_start_dry_run_does_not_submit_market_order(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
    #[case] open_position_on_first_quote: bool,
) {
    config.instrument_id = instrument.id();
    config.dry_run = true;
    config.open_position_on_start_qty = Some(Decimal::ONE);
    config.open_position_on_first_quote = open_position_on_first_quote;
    config.enable_limit_buys = false;
    config.enable_limit_sells = false;
    config.subscribe_quotes = true;
    let instrument_id = instrument.id();
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache);
    let risk_saver = capture_risk_commands();

    tester.on_instrument(&instrument).unwrap();
    if open_position_on_first_quote {
        assert_eq!(tester.pending_open_position_qty, Some(Decimal::ONE));
        tester.on_quote(&quote_for(instrument_id)).unwrap();
    }

    let order_count = tester
        .cache()
        .client_order_ids(None, Some(&instrument_id), None, None)
        .len();
    assert!(tester.pending_open_position_qty.is_none());
    assert!(submit_orders(&risk_saver).is_empty());
    assert_eq!(order_count, 0);
}

#[rstest]
fn test_open_position_on_start_ignores_quote_before_instrument(mut config: ExecTesterConfig) {
    config.open_position_on_start_qty = Some(Decimal::from(1));
    config.open_position_on_first_quote = true;
    config.enable_limit_buys = false;
    config.enable_limit_sells = false;
    config.subscribe_quotes = true;
    let mut tester = ExecTester::new(config);
    let quote = quote_for(tester.config.instrument_id);

    tester.on_quote(&quote).unwrap();
    assert_eq!(tester.pending_open_position_qty, Some(Decimal::from(1)));
}

#[rstest]
fn test_open_position_on_start_opens_without_quote_subscription(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
) {
    config.instrument_id = instrument.id();
    config.open_position_on_start_qty = Some(Decimal::from(1));
    config.open_position_on_first_quote = true;
    config.enable_limit_buys = false;
    config.enable_limit_sells = false;
    config.subscribe_quotes = false;
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache);

    tester.on_instrument(&instrument).unwrap();
    assert!(tester.pending_open_position_qty.is_none());
}

#[rstest]
fn test_on_quote_with_logging(config: ExecTesterConfig) {
    let mut tester = ExecTester::new(config);

    let quote = QuoteTick::new(
        InstrumentId::from("BTCUSDT-PERP.BINANCE"),
        Price::from("50000.0"),
        Price::from("50001.0"),
        Quantity::from("1.0"),
        Quantity::from("1.0"),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    let result = tester.on_quote(&quote);
    assert!(result.is_ok());
}

#[rstest]
fn test_on_quote_without_logging(mut config: ExecTesterConfig) {
    config.log_data = false;
    let mut tester = ExecTester::new(config);

    let quote = QuoteTick::new(
        InstrumentId::from("BTCUSDT-PERP.BINANCE"),
        Price::from("50000.0"),
        Price::from("50001.0"),
        Quantity::from("1.0"),
        Quantity::from("1.0"),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    let result = tester.on_quote(&quote);
    assert!(result.is_ok());
}

#[rstest]
fn test_on_quote_opens_start_position_when_configured(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
) {
    config.log_data = false;
    config.enable_limit_buys = false;
    config.enable_limit_sells = false;
    config.open_position_on_start_qty = Some(Decimal::from(1));
    config.open_position_on_first_quote = true;
    let instrument_id = instrument.id();
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache);
    tester.instrument = Some(instrument);

    let quote = QuoteTick::new(
        InstrumentId::from("ETHUSDT-PERP.BINANCE"),
        Price::from("50000.0"),
        Price::from("50001.0"),
        Quantity::from("1.0"),
        Quantity::from("1.0"),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    let result = tester.on_quote(&quote);
    assert!(result.is_ok());
    assert!(tester.open_position_submitted);

    let first_count = tester
        .cache()
        .client_order_ids(None, Some(&instrument_id), None, None)
        .len();

    let result = tester.on_quote(&quote);
    let second_count = tester
        .cache()
        .client_order_ids(None, Some(&instrument_id), None, None)
        .len();

    assert!(result.is_ok());
    assert_eq!(first_count, 1);
    assert_eq!(second_count, first_count);
}

#[rstest]
fn test_on_quote_does_not_open_start_position_without_first_quote_flag(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
) {
    config.log_data = false;
    config.enable_limit_buys = false;
    config.enable_limit_sells = false;
    config.open_position_on_start_qty = Some(Decimal::from(1));
    let instrument_id = instrument.id();
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache);
    tester.instrument = Some(instrument);

    let quote = QuoteTick::new(
        InstrumentId::from("ETHUSDT-PERP.BINANCE"),
        Price::from("50000.0"),
        Price::from("50001.0"),
        Quantity::from("1.0"),
        Quantity::from("1.0"),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    let result = tester.on_quote(&quote);
    let order_count = tester
        .cache()
        .client_order_ids(None, Some(&instrument_id), None, None)
        .len();

    assert!(result.is_ok());
    assert!(!tester.open_position_submitted);
    assert_eq!(order_count, 0);
}

#[rstest]
fn test_on_quote_waits_for_instrument_before_opening_start_position(mut config: ExecTesterConfig) {
    config.log_data = false;
    config.enable_limit_buys = false;
    config.enable_limit_sells = false;
    config.open_position_on_start_qty = Some(Decimal::from(1));
    config.open_position_on_first_quote = true;
    let cache = Rc::new(RefCell::new(Cache::default()));
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache);

    let quote = QuoteTick::new(
        InstrumentId::from("ETHUSDT-PERP.BINANCE"),
        Price::from("50000.0"),
        Price::from("50001.0"),
        Quantity::from("1.0"),
        Quantity::from("1.0"),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    let result = tester.on_quote(&quote);

    assert!(result.is_ok());
    assert!(!tester.open_position_submitted);
}

#[rstest]
fn test_on_instrument_opens_start_position_immediately_by_default(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
) {
    config.open_position_on_start_qty = Some(Decimal::from(1));
    let instrument_id = instrument.id();
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache);

    let result = tester.on_instrument(&instrument);

    let cache_ref = tester.cache();
    let orders = cache_ref
        .client_order_ids(None, Some(&instrument_id), None, None)
        .into_iter()
        .filter_map(|client_order_id| cache_ref.order(&client_order_id))
        .collect::<Vec<_>>();
    assert!(result.is_ok());
    assert!(tester.open_position_submitted);
    assert_eq!(orders.len(), 1);
    assert_eq!(orders[0].order_type(), OrderType::Market);
    assert_eq!(orders[0].order_side(), OrderSide::Buy);
}

#[rstest]
fn test_on_trade_with_logging(config: ExecTesterConfig) {
    let mut tester = ExecTester::new(config);

    let trade = TradeTick::new(
        InstrumentId::from("BTCUSDT-PERP.BINANCE"),
        Price::from("50000.0"),
        Quantity::from("0.1"),
        AggressorSide::Buy,
        TradeId::new("12345"),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    let result = tester.on_trade(&trade);
    assert!(result.is_ok());
}

#[rstest]
fn test_on_trade_without_logging(mut config: ExecTesterConfig) {
    config.log_data = false;
    let mut tester = ExecTester::new(config);

    let trade = TradeTick::new(
        InstrumentId::from("BTCUSDT-PERP.BINANCE"),
        Price::from("50000.0"),
        Quantity::from("0.1"),
        AggressorSide::Buy,
        TradeId::new("12345"),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    let result = tester.on_trade(&trade);
    assert!(result.is_ok());
}

#[rstest]
fn test_on_book_without_bids_or_asks(config: ExecTesterConfig) {
    let mut tester = ExecTester::new(config);

    let book = OrderBook::new(InstrumentId::from("BTCUSDT-PERP.BINANCE"), BookType::L2_MBP);

    let result = tester.on_book(&book);
    assert!(result.is_ok());
}

#[rstest]
fn test_on_book_deltas_with_logging(config: ExecTesterConfig) {
    let mut tester = ExecTester::new(config);
    let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
    let delta = OrderBookDeltaTestBuilder::new(instrument_id).build();
    let deltas = OrderBookDeltas::new(instrument_id, vec![delta]);

    let result = tester.on_book_deltas(&deltas);

    assert!(result.is_ok());
}

#[rstest]
fn test_on_book_deltas_without_logging(mut config: ExecTesterConfig) {
    config.log_data = false;
    let mut tester = ExecTester::new(config);
    let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
    let delta = OrderBookDeltaTestBuilder::new(instrument_id).build();
    let deltas = OrderBookDeltas::new(instrument_id, vec![delta]);

    let result = tester.on_book_deltas(&deltas);

    assert!(result.is_ok());
}

#[rstest]
fn test_on_bar_with_logging(config: ExecTesterConfig) {
    let mut tester = ExecTester::new(config);
    let bar = stub_bar();

    let result = tester.on_bar(&bar);

    assert!(result.is_ok());
}

#[rstest]
fn test_on_bar_without_logging(mut config: ExecTesterConfig) {
    config.log_data = false;
    let mut tester = ExecTester::new(config);
    let bar = stub_bar();

    let result = tester.on_bar(&bar);

    assert!(result.is_ok());
}

#[rstest]
fn test_on_mark_price_with_logging(config: ExecTesterConfig) {
    let mut tester = ExecTester::new(config);
    let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
    let mark_price = MarkPriceUpdate::new(
        instrument_id,
        Price::from("50000.0"),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    let result = tester.on_mark_price(&mark_price);

    assert!(result.is_ok());
}

#[rstest]
fn test_on_mark_price_without_logging(mut config: ExecTesterConfig) {
    config.log_data = false;
    let mut tester = ExecTester::new(config);
    let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
    let mark_price = MarkPriceUpdate::new(
        instrument_id,
        Price::from("50000.0"),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    let result = tester.on_mark_price(&mark_price);

    assert!(result.is_ok());
}

#[rstest]
fn test_on_index_price_with_logging(config: ExecTesterConfig) {
    let mut tester = ExecTester::new(config);
    let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
    let index_price = IndexPriceUpdate::new(
        instrument_id,
        Price::from("49999.0"),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    let result = tester.on_index_price(&index_price);

    assert!(result.is_ok());
}

#[rstest]
fn test_on_index_price_without_logging(mut config: ExecTesterConfig) {
    config.log_data = false;
    let mut tester = ExecTester::new(config);
    let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
    let index_price = IndexPriceUpdate::new(
        instrument_id,
        Price::from("49999.0"),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    let result = tester.on_index_price(&index_price);

    assert!(result.is_ok());
}

#[rstest]
fn test_on_stop_dry_run(config: ExecTesterConfig, instrument: InstrumentAny) {
    let instrument_id = instrument.id();
    let position_id = PositionId::from("P-DRY-RUN");
    let opening_fill = OrderFilledSpec::builder()
        .trader_id(TraderId::from("TRADER-001"))
        .strategy_id(config.base.strategy_id.unwrap())
        .instrument_id(instrument_id)
        .client_order_id(ClientOrderId::from("O-DRY-RUN-POSITION"))
        .position_id(position_id)
        .trade_id(TradeId::from("T-DRY-RUN-POSITION"))
        .order_side(OrderSide::Buy)
        .last_qty(Quantity::from("0.002"))
        .last_px(Price::from("3000.00"))
        .currency(instrument.quote_currency())
        .build();
    let position = Position::new(&instrument, opening_fill);
    let cache = create_cache_with_instrument(&instrument);
    cache
        .borrow_mut()
        .add_position(&position, OmsType::Hedging)
        .unwrap();
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache.clone());
    tester.instrument = Some(instrument);
    tester
        .submit_limit_order(OrderSide::Buy, Price::from("2999.00"))
        .unwrap();
    let client_order_id = tester.buy_order.as_ref().unwrap().client_order_id();
    ack_order_in_cache(&cache, client_order_id, "V-DRY-RUN");
    tester.config.dry_run = true;
    let exec_saver = capture_exec_commands();
    let risk_saver = capture_risk_commands();

    tester.on_stop().unwrap();

    assert!(exec_saver.get_messages().is_empty());
    assert!(risk_saver.get_messages().is_empty());
    assert_eq!(
        cache.borrow().order(&client_order_id).unwrap().status(),
        OrderStatus::Accepted
    );
    assert_eq!(
        cache.borrow().position(&position_id).unwrap().quantity,
        Quantity::from("0.002")
    );
}

#[rstest]
#[case::partially_fillable("5.19750000", Some("5.19000000"), "0.00750000")]
#[case::not_fillable("0.00750000", None, "0.00750000")]
fn test_on_stop_preserves_non_fillable_position_residual(
    mut config: ExecTesterConfig,
    #[case] opening_quantity: &str,
    #[case] expected_close_quantity: Option<&str>,
    #[case] expected_residual: &str,
) {
    let mut binary = binary_option();
    binary.size_precision = 6;
    binary.size_increment = Quantity::from("0.000001");
    let instrument = InstrumentAny::BinaryOption(binary);
    let instrument_id = instrument.id();
    let strategy_id = config.base.strategy_id.unwrap();
    let position_id = PositionId::from("P-POLYMARKET-RESIDUAL");
    let opening_fill = OrderFilledSpec::builder()
        .trader_id(TraderId::from("TRADER-001"))
        .strategy_id(strategy_id)
        .instrument_id(instrument_id)
        .client_order_id(ClientOrderId::from("O-POLYMARKET-BUY"))
        .position_id(position_id)
        .trade_id(TradeId::from("T-POLYMARKET-BUY"))
        .order_side(OrderSide::Buy)
        .last_qty(Quantity::from(opening_quantity))
        .last_px(Price::from("0.9620"))
        .currency(instrument.quote_currency())
        .build();
    let mut position = Position::new(&instrument, opening_fill);
    let cache = create_cache_with_instrument(&instrument);
    cache
        .borrow_mut()
        .add_position(&position, OmsType::Hedging)
        .unwrap();

    config.instrument_id = instrument_id;
    config.cancel_orders_on_stop = false;
    config.close_positions_qty_precision = Some(2);
    config.close_positions_time_in_force = Some(TimeInForce::Ioc);
    config.reduce_only_on_stop = false;
    config.can_unsubscribe = false;
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache);
    let risk_saver = capture_risk_commands();

    tester.on_stop().unwrap();

    let submits = submit_orders(&risk_saver);
    if let Some(expected_close_quantity) = expected_close_quantity {
        assert_eq!(submits.len(), 1);
        let close = &submits[0];
        assert_eq!(close.position_id, Some(position_id));
        assert_eq!(close.order_init.order_side, OrderSide::Sell);
        assert_eq!(
            close.order_init.quantity,
            Quantity::from(expected_close_quantity),
        );
        assert_eq!(close.order_init.time_in_force, TimeInForce::Ioc);
        assert!(!close.order_init.quote_quantity);
        assert!(!close.order_init.reduce_only);

        let closing_fill = OrderFilledSpec::builder()
            .trader_id(TraderId::from("TRADER-001"))
            .strategy_id(strategy_id)
            .instrument_id(instrument_id)
            .client_order_id(close.client_order_id)
            .position_id(position_id)
            .trade_id(TradeId::from("T-POLYMARKET-SELL"))
            .order_side(OrderSide::Sell)
            .last_qty(close.order_init.quantity)
            .last_px(Price::from("0.9600"))
            .currency(instrument.quote_currency())
            .build();
        position.apply(&closing_fill);
    } else {
        assert!(submits.is_empty());
    }

    assert_eq!(position.quantity, Quantity::from(expected_residual));
    assert!(position.is_open());
    assert!(!position.is_closed());
}

#[rstest]
fn test_maintain_orders_dry_run_does_nothing(mut config: ExecTesterConfig) {
    config.dry_run = true;
    config.enable_limit_buys = true;
    config.enable_limit_sells = true;
    let mut tester = ExecTester::new(config);

    let best_bid = Price::from("50000.0");
    let best_ask = Price::from("50001.0");

    tester.maintain_orders(best_bid, best_ask);

    assert!(tester.buy_order.is_none());
    assert!(tester.sell_order.is_none());
}

#[rstest]
fn test_maintain_orders_no_instrument_does_nothing(config: ExecTesterConfig) {
    let mut tester = ExecTester::new(config);

    let best_bid = Price::from("50000.0");
    let best_ask = Price::from("50001.0");

    tester.maintain_orders(best_bid, best_ask);

    assert!(tester.buy_order.is_none());
    assert!(tester.sell_order.is_none());
}

#[rstest]
fn test_submit_limit_order_no_instrument_returns_error(config: ExecTesterConfig) {
    let mut tester = ExecTester::new(config);

    let result = tester.submit_limit_order(OrderSide::Buy, Price::from("50000.0"));

    assert!(result.is_err());
    assert!(result.unwrap_err().to_string().contains("No instrument"));
}

#[rstest]
fn test_submit_limit_order_dry_run_returns_ok(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
) {
    config.dry_run = true;
    let mut tester = ExecTester::new(config);
    tester.instrument = Some(instrument);

    let result = tester.submit_limit_order(OrderSide::Buy, Price::from("50000.0"));

    assert!(result.is_ok());
    assert!(tester.buy_order.is_none());
}

#[rstest]
fn test_submit_limit_order_buys_disabled_returns_ok(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
) {
    config.enable_limit_buys = false;
    let mut tester = ExecTester::new(config);
    tester.instrument = Some(instrument);

    let result = tester.submit_limit_order(OrderSide::Buy, Price::from("50000.0"));

    assert!(result.is_ok());
    assert!(tester.buy_order.is_none());
}

#[rstest]
fn test_submit_limit_order_sells_disabled_returns_ok(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
) {
    config.enable_limit_sells = false;
    let mut tester = ExecTester::new(config);
    tester.instrument = Some(instrument);

    let result = tester.submit_limit_order(OrderSide::Sell, Price::from("50000.0"));

    assert!(result.is_ok());
    assert!(tester.sell_order.is_none());
}

#[rstest]
fn test_submit_stop_order_no_instrument_returns_error(config: ExecTesterConfig) {
    let mut tester = ExecTester::new(config);

    let result = tester.submit_stop_order(OrderSide::Buy, Price::from("51000.0"), None);

    assert!(result.is_err());
    assert!(result.unwrap_err().to_string().contains("No instrument"));
}

#[rstest]
fn test_submit_stop_order_dry_run_returns_ok(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
) {
    config.dry_run = true;
    config.enable_stop_buys = true;
    let mut tester = ExecTester::new(config);
    tester.instrument = Some(instrument);

    let result = tester.submit_stop_order(OrderSide::Buy, Price::from("51000.0"), None);

    assert!(result.is_ok());
    assert!(tester.buy_stop_order.is_none());
}

#[rstest]
fn test_submit_stop_order_buys_disabled_returns_ok(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
) {
    config.enable_stop_buys = false;
    let mut tester = ExecTester::new(config);
    tester.instrument = Some(instrument);

    let result = tester.submit_stop_order(OrderSide::Buy, Price::from("51000.0"), None);

    assert!(result.is_ok());
    assert!(tester.buy_stop_order.is_none());
}

#[rstest]
fn test_submit_stop_limit_without_limit_price_returns_error(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
) {
    config.enable_stop_buys = true;
    config.stop_order_type = OrderType::StopLimit;
    let mut tester = ExecTester::new(config);
    tester.instrument = Some(instrument);

    // Cannot actually submit without a registered OrderFactory
}

#[rstest]
fn test_open_position_no_instrument_returns_error(config: ExecTesterConfig) {
    let mut tester = ExecTester::new(config);

    let result = tester.open_position(Decimal::from(1));

    assert!(result.is_err());
    assert!(result.unwrap_err().to_string().contains("No instrument"));
}

#[rstest]
fn test_open_position_zero_quantity_returns_ok(
    config: ExecTesterConfig,
    instrument: InstrumentAny,
) {
    let mut tester = ExecTester::new(config);
    tester.instrument = Some(instrument);

    let result = tester.open_position(Decimal::ZERO);

    assert!(result.is_ok());
}

#[rstest]
fn test_config_with_enable_brackets() {
    let config = ExecTesterConfig::builder()
        .enable_brackets(true)
        .build()
        .unwrap();
    assert!(config.enable_brackets);
}

#[rstest]
fn test_config_with_bracket_offset_ticks() {
    let config = ExecTesterConfig::builder()
        .bracket_offset_ticks(1000)
        .build()
        .unwrap();
    assert_eq!(config.bracket_offset_ticks, 1000);
}

#[rstest]
fn test_config_with_test_reject_post_only() {
    let config = ExecTesterConfig::builder()
        .test_reject_post_only(true)
        .build()
        .unwrap();
    assert!(config.test_reject_post_only);
}

#[rstest]
fn test_config_with_test_reject_reduce_only() {
    let config = ExecTesterConfig::builder()
        .test_reject_reduce_only(true)
        .build()
        .unwrap();
    assert!(config.test_reject_reduce_only);
}

#[rstest]
fn test_config_with_emulation_trigger() {
    let config = ExecTesterConfig::builder()
        .emulation_trigger(TriggerType::LastPrice)
        .build()
        .unwrap();
    assert_eq!(config.emulation_trigger, Some(TriggerType::LastPrice));
}

#[rstest]
fn test_config_with_use_quote_quantity() {
    let config = ExecTesterConfig::builder()
        .use_quote_quantity(true)
        .build()
        .unwrap();
    assert!(config.use_quote_quantity);
}

#[rstest]
fn test_config_with_order_params() {
    use serde_json::Value;
    let params = Params::new([("key".to_string(), Value::String("value".to_string()))].into());
    let config = ExecTesterConfig::builder()
        .order_params(params.clone())
        .build()
        .unwrap();
    assert_eq!(config.order_params, Some(params));
}

#[rstest]
fn test_submit_bracket_order_no_instrument_returns_error(config: ExecTesterConfig) {
    let mut tester = ExecTester::new(config);

    let result = tester.submit_bracket_order(OrderSide::Buy, Price::from("50000.0"));

    assert!(result.is_err());
    assert!(result.unwrap_err().to_string().contains("No instrument"));
}

#[rstest]
fn test_submit_bracket_order_dry_run_returns_ok(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
) {
    config.dry_run = true;
    config.enable_brackets = true;
    let mut tester = ExecTester::new(config);
    tester.instrument = Some(instrument);

    let result = tester.submit_bracket_order(OrderSide::Buy, Price::from("50000.0"));

    assert!(result.is_ok());
    assert!(tester.buy_order.is_none());
}

#[rstest]
fn test_submit_bracket_order_unsupported_entry_type_returns_error(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
) {
    config.enable_brackets = true;
    config.bracket_entry_order_type = OrderType::Market;
    let mut tester = ExecTester::new(config);
    tester.instrument = Some(instrument);

    let result = tester.submit_bracket_order(OrderSide::Buy, Price::from("50000.0"));

    assert!(result.is_err());
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("Only Limit entry orders are supported")
    );
}

#[rstest]
fn test_submit_bracket_order_buys_disabled_returns_ok(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
) {
    config.enable_brackets = true;
    config.enable_limit_buys = false;
    let mut tester = ExecTester::new(config);
    tester.instrument = Some(instrument);

    let result = tester.submit_bracket_order(OrderSide::Buy, Price::from("50000.0"));

    assert!(result.is_ok());
    assert!(tester.buy_order.is_none());
}

#[rstest]
fn test_submit_bracket_order_sells_disabled_returns_ok(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
) {
    config.enable_brackets = true;
    config.enable_limit_sells = false;
    let mut tester = ExecTester::new(config);
    tester.instrument = Some(instrument);

    let result = tester.submit_bracket_order(OrderSide::Sell, Price::from("50000.0"));

    assert!(result.is_ok());
    assert!(tester.sell_order.is_none());
}

#[rstest]
fn test_submit_limit_order_creates_buy_order(config: ExecTesterConfig, instrument: InstrumentAny) {
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache);
    tester.instrument = Some(instrument);

    let result = tester.submit_limit_order(OrderSide::Buy, Price::from("3000.0"));

    assert!(result.is_ok());
    assert!(tester.buy_order.is_some());
    let order = tester.buy_order.unwrap();
    assert_eq!(order.order_side(), OrderSide::Buy);
    assert_eq!(order.order_type(), OrderType::Limit);
}

#[rstest]
fn test_submit_limit_order_creates_sell_order(config: ExecTesterConfig, instrument: InstrumentAny) {
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache);
    tester.instrument = Some(instrument);

    let result = tester.submit_limit_order(OrderSide::Sell, Price::from("3000.0"));

    assert!(result.is_ok());
    assert!(tester.sell_order.is_some());
    let order = tester.sell_order.unwrap();
    assert_eq!(order.order_side(), OrderSide::Sell);
    assert_eq!(order.order_type(), OrderType::Limit);
}

#[rstest]
fn test_submit_limit_order_with_post_only(mut config: ExecTesterConfig, instrument: InstrumentAny) {
    config.use_post_only = true;
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache);
    tester.instrument = Some(instrument);

    let result = tester.submit_limit_order(OrderSide::Buy, Price::from("3000.0"));

    assert!(result.is_ok());
    let order = tester.buy_order.unwrap();
    assert!(order.is_post_only());
}

#[rstest]
fn test_submit_limit_order_with_test_reject_post_only_implies_post_only(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
) {
    config.test_reject_post_only = true;
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache);
    tester.instrument = Some(instrument);

    let result = tester.submit_limit_order(OrderSide::Buy, Price::from("3000.0"));

    assert!(result.is_ok());
    let order = tester.buy_order.unwrap();
    assert!(order.is_post_only());
}

#[rstest]
fn test_submit_limit_order_with_expire_time(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
) {
    config.order_expire_time_delta_mins = Some(3);
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache);
    tester.instrument = Some(instrument);

    let result = tester.submit_limit_order(OrderSide::Buy, Price::from("3000.0"));

    assert!(result.is_ok());
    let order = tester.buy_order.unwrap();
    assert_eq!(order.time_in_force(), TimeInForce::Gtd);
    assert_eq!(
        order.expire_time(),
        Some(UnixNanos::from(180_000_000_000_u64)),
    );
}

#[rstest]
fn test_submit_limit_order_with_order_params(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
) {
    use serde_json::Value;
    let params = Params::new([("tdMode".to_string(), Value::String("cross".to_string()))].into());
    config.order_params = Some(params);
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache);
    tester.instrument = Some(instrument);

    let result = tester.submit_limit_order(OrderSide::Buy, Price::from("3000.0"));

    assert!(result.is_ok());
    assert!(tester.buy_order.is_some());
}

#[rstest]
fn test_submit_stop_market_order_creates_order(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
) {
    config.enable_stop_buys = true;
    config.stop_order_type = OrderType::StopMarket;
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache);
    tester.instrument = Some(instrument);

    let result = tester.submit_stop_order(OrderSide::Buy, Price::from("3500.0"), None);

    assert!(result.is_ok());
    assert!(tester.buy_stop_order.is_some());
    let order = tester.buy_stop_order.unwrap();
    assert_eq!(order.order_type(), OrderType::StopMarket);
    assert_eq!(order.trigger_price(), Some(Price::from("3500.0")));
}

#[rstest]
fn test_submit_stop_limit_order_creates_order(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
) {
    config.enable_stop_sells = true;
    config.stop_order_type = OrderType::StopLimit;
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache);
    tester.instrument = Some(instrument);

    let result = tester.submit_stop_order(
        OrderSide::Sell,
        Price::from("2500.0"),
        Some(Price::from("2490.0")),
    );

    assert!(result.is_ok());
    assert!(tester.sell_stop_order.is_some());
    let order = tester.sell_stop_order.unwrap();
    assert_eq!(order.order_type(), OrderType::StopLimit);
    assert_eq!(order.trigger_price(), Some(Price::from("2500.0")));
    assert_eq!(order.price(), Some(Price::from("2490.0")));
}

#[rstest]
fn test_submit_market_if_touched_order_creates_order(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
) {
    config.enable_stop_buys = true;
    config.stop_order_type = OrderType::MarketIfTouched;
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache);
    tester.instrument = Some(instrument);

    let result = tester.submit_stop_order(OrderSide::Buy, Price::from("2800.0"), None);

    assert!(result.is_ok());
    assert!(tester.buy_stop_order.is_some());
    let order = tester.buy_stop_order.unwrap();
    assert_eq!(order.order_type(), OrderType::MarketIfTouched);
}

#[rstest]
fn test_submit_limit_if_touched_order_creates_order(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
) {
    config.enable_stop_sells = true;
    config.stop_order_type = OrderType::LimitIfTouched;
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache);
    tester.instrument = Some(instrument);

    let result = tester.submit_stop_order(
        OrderSide::Sell,
        Price::from("3200.0"),
        Some(Price::from("3190.0")),
    );

    assert!(result.is_ok());
    assert!(tester.sell_stop_order.is_some());
    let order = tester.sell_stop_order.unwrap();
    assert_eq!(order.order_type(), OrderType::LimitIfTouched);
}

#[rstest]
fn test_submit_trailing_stop_market_order_creates_order_with_activation_price(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
) {
    config.enable_stop_sells = true;
    config.stop_order_type = OrderType::TrailingStopMarket;
    config.trailing_offset = Some(Decimal::from(25));
    config.trailing_offset_type = TrailingOffsetType::BasisPoints;
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache);
    tester.instrument = Some(instrument);

    let result = tester.submit_stop_order(OrderSide::Sell, Price::from("3200.0"), None);

    assert!(result.is_ok());
    assert!(tester.sell_stop_order.is_some());
    let order = tester.sell_stop_order.unwrap();
    assert_eq!(order.order_type(), OrderType::TrailingStopMarket);
    assert_eq!(order.trigger_price(), Some(Price::from("3200.0")));
    assert_eq!(order.activation_price(), Some(Price::from("3200.0")));
}

#[rstest]
fn test_maintain_stop_buy_orders_trailing_stop_places_activation_below_market(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
) {
    config.enable_limit_buys = false;
    config.enable_limit_sells = false;
    config.enable_stop_buys = true;
    config.stop_order_type = OrderType::TrailingStopMarket;
    config.trailing_offset = Some(Decimal::from(25));
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache);
    tester.instrument = Some(instrument);

    tester.maintain_orders(Price::from("3000.0"), Price::from("3000.5"));

    let order = tester.buy_stop_order.unwrap();
    assert_eq!(order.order_type(), OrderType::TrailingStopMarket);
    assert_eq!(order.trigger_price(), Some(Price::from("2999.0")));
    assert_eq!(order.activation_price(), Some(Price::from("2999.0")));
}

#[rstest]
fn test_maintain_stop_sell_orders_trailing_stop_places_activation_above_market(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
) {
    config.enable_limit_buys = false;
    config.enable_limit_sells = false;
    config.enable_stop_sells = true;
    config.stop_order_type = OrderType::TrailingStopMarket;
    config.trailing_offset = Some(Decimal::from(25));
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache);
    tester.instrument = Some(instrument);

    tester.maintain_orders(Price::from("3000.0"), Price::from("3000.5"));

    let order = tester.sell_stop_order.unwrap();
    assert_eq!(order.order_type(), OrderType::TrailingStopMarket);
    assert_eq!(order.trigger_price(), Some(Price::from("3001.5")));
    assert_eq!(order.activation_price(), Some(Price::from("3001.5")));
}

#[rstest]
fn test_submit_stop_order_with_emulation_trigger(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
) {
    config.enable_stop_buys = true;
    config.stop_order_type = OrderType::StopMarket;
    config.emulation_trigger = Some(TriggerType::LastPrice);
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache);
    tester.instrument = Some(instrument);

    let result = tester.submit_stop_order(OrderSide::Buy, Price::from("3500.0"), None);

    assert!(result.is_ok());
    let order = tester.buy_stop_order.unwrap();
    assert_eq!(order.emulation_trigger(), Some(TriggerType::LastPrice));
}

#[rstest]
fn test_submit_bracket_order_creates_order_list(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
) {
    config.enable_brackets = true;
    config.bracket_offset_ticks = 100;
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache);
    tester.instrument = Some(instrument);

    let result = tester.submit_bracket_order(OrderSide::Buy, Price::from("3000.0"));

    assert!(result.is_ok());
    assert!(tester.buy_order.is_some());
    let order = tester.buy_order.unwrap();
    assert_eq!(order.order_side(), OrderSide::Buy);
    assert_eq!(order.order_type(), OrderType::Limit);
    assert_eq!(order.contingency_type(), Some(ContingencyType::Oto));
}

#[rstest]
fn test_config_bracket_defaults(config: ExecTesterConfig) {
    let legacy: ExecTesterConfig = serde_json::from_str("{}").unwrap();

    for config in [config, ExecTesterConfig::default(), legacy] {
        assert_eq!(config.bracket_contingency_type, ContingencyType::Ouo);
        assert_eq!(config.bracket_tp_order_type, OrderType::Limit);
        assert!(config.bracket_exit_reduce_only);
    }
}

#[rstest]
#[case::reduce_only(true)]
#[case::not_reduce_only(false)]
fn test_submit_bracket_order_exit_reduce_only(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
    #[case] exit_reduce_only: bool,
) {
    config.enable_brackets = true;
    config.bracket_exit_reduce_only = exit_reduce_only;
    let instrument_id = instrument.id();
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache.clone());
    tester.instrument = Some(instrument);

    tester
        .submit_bracket_order(OrderSide::Buy, Price::from("3035.00"))
        .expect("bracket submission");

    let cache = cache.borrow();
    let orders = cache.orders(None, Some(&instrument_id), None, None, None);
    let mut reduce_only: Vec<(OrderType, OrderSide, bool)> = orders
        .iter()
        .map(|order| {
            (
                order.order_type(),
                order.order_side(),
                order.is_reduce_only(),
            )
        })
        .collect();
    reduce_only.sort_by_key(|(order_type, order_side, _)| {
        (
            *order_side != OrderSide::Buy,
            *order_type != OrderType::Limit,
        )
    });
    assert_eq!(
        reduce_only,
        vec![
            (OrderType::Limit, OrderSide::Buy, false),
            (OrderType::Limit, OrderSide::Sell, exit_reduce_only),
            (OrderType::StopMarket, OrderSide::Sell, exit_reduce_only),
        ]
    );
}

#[rstest]
#[case::buy_limit(OrderSide::Buy, OrderType::Limit, "3036.25", "3033.75")]
#[case::sell_limit(OrderSide::Sell, OrderType::Limit, "3033.75", "3036.25")]
#[case::buy_market_if_touched(OrderSide::Buy, OrderType::MarketIfTouched, "3036.25", "3033.75")]
#[case::sell_market_if_touched(OrderSide::Sell, OrderType::MarketIfTouched, "3033.75", "3036.25")]
#[case::buy_limit_if_touched(OrderSide::Buy, OrderType::LimitIfTouched, "3036.25", "3033.75")]
#[case::sell_limit_if_touched(OrderSide::Sell, OrderType::LimitIfTouched, "3033.75", "3036.25")]
fn test_submit_bracket_order_exit_shape(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
    #[case] side: OrderSide,
    #[case] tp_type: OrderType,
    #[case] tp_price: &str,
    #[case] sl_trigger: &str,
    #[values(None, Some(3))] expire_mins: Option<u64>,
) {
    config.enable_brackets = true;
    config.bracket_contingency_type = ContingencyType::Oco;
    config.bracket_tp_order_type = tp_type;
    config.bracket_offset_ticks = 125;
    config.order_qty = Quantity::from("0.017");
    config.limit_time_in_force = Some(TimeInForce::Day);
    config.order_expire_time_delta_mins = expire_mins;
    config.stop_time_in_force = Some(TimeInForce::Gtc);
    config.stop_trigger_type = TriggerType::MarkPrice;
    config.use_post_only = true;
    let instrument_id = instrument.id();
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache.clone());
    tester.instrument = Some(instrument);

    tester
        .submit_bracket_order(side, Price::from("3035.00"))
        .expect("bracket submission");

    let cache = cache.borrow();
    let orders = cache.orders(None, Some(&instrument_id), None, None, None);
    let entry = orders
        .iter()
        .find(|order| order.parent_order_id().is_none())
        .unwrap();
    let tp = orders
        .iter()
        .find(|order| order.parent_order_id().is_some() && order.order_type() == tp_type)
        .unwrap();
    let sl = orders
        .iter()
        .find(|order| order.order_type() == OrderType::StopMarket)
        .unwrap();

    let exit_side = match side {
        OrderSide::Buy => OrderSide::Sell,
        OrderSide::Sell => OrderSide::Buy,
    };

    let tp_price = Price::from(tp_price);

    assert_eq!(orders.len(), 3);
    assert_eq!(entry.order_side(), side);
    assert_eq!(entry.order_type(), OrderType::Limit);
    assert_eq!(entry.price(), Some(Price::from("3035.00")));
    assert_eq!(entry.quantity(), Quantity::from("0.017"));
    assert_eq!(entry.time_in_force(), TimeInForce::Day);
    assert_eq!(entry.contingency_type(), Some(ContingencyType::Oto));
    assert!(entry.is_post_only());
    assert!(!entry.is_reduce_only());
    assert_eq!(
        entry.linked_order_ids(),
        Some([sl.client_order_id(), tp.client_order_id()].as_slice())
    );

    for order in [tp, sl] {
        assert_eq!(order.instrument_id(), instrument_id);
        assert_eq!(order.order_side(), exit_side);
        assert_eq!(order.quantity(), Quantity::from("0.017"));
        assert_eq!(order.contingency_type(), Some(ContingencyType::Oco));
        assert_eq!(order.parent_order_id(), Some(entry.client_order_id()));
        assert_eq!(order.order_list_id(), entry.order_list_id());
        assert!(order.is_reduce_only());
    }

    assert_eq!(
        tp.price(),
        (tp_type != OrderType::MarketIfTouched).then_some(tp_price)
    );
    assert_eq!(
        tp.trigger_price(),
        (tp_type != OrderType::Limit).then_some(tp_price)
    );
    assert_eq!(
        tp.trigger_type(),
        (tp_type != OrderType::Limit).then_some(TriggerType::Default)
    );
    assert_eq!(tp.time_in_force(), TimeInForce::Day);
    assert_eq!(tp.is_post_only(), tp_type != OrderType::MarketIfTouched);
    assert_eq!(
        tp.linked_order_ids(),
        Some([sl.client_order_id()].as_slice())
    );
    assert_eq!(sl.price(), None);
    assert_eq!(sl.trigger_price(), Some(Price::from(sl_trigger)));
    assert_eq!(sl.trigger_type(), Some(TriggerType::MarkPrice));
    assert_eq!(sl.time_in_force(), TimeInForce::Gtc);
    assert!(!sl.is_post_only());
    assert_eq!(
        sl.linked_order_ids(),
        Some([tp.client_order_id()].as_slice())
    );
}

#[rstest]
#[case::contingency(
    ContingencyType::Oto,
    OrderType::Limit,
    "Bracket exits require OCO or OUO contingency, was Oto"
)]
#[case::take_profit(
    ContingencyType::Ouo,
    OrderType::Market,
    "Bracket take-profit requires LIMIT, MARKET_IF_TOUCHED, or LIMIT_IF_TOUCHED, was Market"
)]
fn test_submit_bracket_order_rejects_unsupported_exit_shape(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
    #[case] contingency: ContingencyType,
    #[case] tp_type: OrderType,
    #[case] reason: &str,
) {
    config.enable_brackets = true;
    config.bracket_contingency_type = contingency;
    config.bracket_tp_order_type = tp_type;
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache.clone());
    tester.instrument = Some(instrument);

    let error = tester
        .submit_bracket_order(OrderSide::Buy, Price::from("3035.00"))
        .unwrap_err();

    assert_eq!(error.to_string(), reason);
    assert_eq!(cache.borrow().orders(None, None, None, None, None).len(), 0);
}

#[rstest]
#[case::explicit(Some(TimeInForce::Gtd), None)]
#[case::explicit_with_expiry(Some(TimeInForce::Gtd), Some(3))]
#[case::expiry_minutes(None, Some(3))]
fn test_submit_bracket_order_rejects_gtd_take_profit(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
    #[case] time_in_force: Option<TimeInForce>,
    #[case] expire_mins: Option<u64>,
    #[values(
        OrderType::Limit,
        OrderType::MarketIfTouched,
        OrderType::LimitIfTouched
    )]
    tp_type: OrderType,
    #[values(OrderSide::Buy, OrderSide::Sell)] side: OrderSide,
) {
    config.enable_brackets = true;
    config.bracket_tp_order_type = tp_type;
    config.limit_time_in_force = time_in_force;
    config.order_expire_time_delta_mins = expire_mins;
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache.clone());
    tester.instrument = Some(instrument);
    let risk_saver = capture_risk_commands();
    let exec_saver = capture_exec_commands();

    let error = tester
        .submit_bracket_order(side, Price::from("3035.00"))
        .unwrap_err();

    assert_eq!(
        error.to_string(),
        "GTD time in force not supported for bracket take-profit legs"
    );
    assert_eq!(cache.borrow().orders(None, None, None, None, None).len(), 0);
    assert!(tester.buy_order.is_none());
    assert!(tester.sell_order.is_none());
    assert!(risk_saver.get_messages().is_empty());
    assert!(exec_saver.get_messages().is_empty());
}

#[rstest]
fn test_submit_bracket_order_sell_creates_order_list(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
) {
    config.enable_brackets = true;
    config.bracket_offset_ticks = 100;
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache);
    tester.instrument = Some(instrument);

    let result = tester.submit_bracket_order(OrderSide::Sell, Price::from("3000.0"));

    assert!(result.is_ok());
    assert!(tester.sell_order.is_some());
    let order = tester.sell_order.unwrap();
    assert_eq!(order.order_side(), OrderSide::Sell);
    assert_eq!(order.contingency_type(), Some(ContingencyType::Oto));
}

#[rstest]
fn test_open_position_creates_market_order(config: ExecTesterConfig, instrument: InstrumentAny) {
    let instrument_id = instrument.id();
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache);
    tester.instrument = Some(instrument);

    let result = tester.open_position(Decimal::from(1));

    let cache_ref = tester.cache();
    let orders = cache_ref
        .client_order_ids(None, Some(&instrument_id), None, None)
        .into_iter()
        .filter_map(|client_order_id| cache_ref.order(&client_order_id))
        .collect::<Vec<_>>();
    assert!(result.is_ok());
    assert_eq!(orders.len(), 1);
    assert_eq!(orders[0].order_type(), OrderType::Market);
    assert_eq!(orders[0].order_side(), OrderSide::Buy);
    assert_eq!(orders[0].quantity(), Quantity::from("1.00000000"));
    assert_eq!(orders[0].time_in_force(), TimeInForce::Gtc);
}

#[rstest]
fn test_open_position_with_reduce_only_rejection(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
) {
    config.test_reject_reduce_only = true;
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache);
    tester.instrument = Some(instrument);

    // Should succeed in creating order (rejection happens at exchange)
    let result = tester.open_position(Decimal::from(1));

    assert!(result.is_ok());
}

#[rstest]
fn test_submit_stop_limit_without_limit_price_fails(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
) {
    config.enable_stop_buys = true;
    config.stop_order_type = OrderType::StopLimit;
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache);
    tester.instrument = Some(instrument);

    let result = tester.submit_stop_order(OrderSide::Buy, Price::from("3500.0"), None);

    assert!(result.is_err());
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("requires limit_price")
    );
}

#[rstest]
fn test_submit_limit_if_touched_without_limit_price_fails(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
) {
    config.enable_stop_sells = true;
    config.stop_order_type = OrderType::LimitIfTouched;
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache);
    tester.instrument = Some(instrument);

    let result = tester.submit_stop_order(OrderSide::Sell, Price::from("3200.0"), None);

    assert!(result.is_err());
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("requires limit_price")
    );
}

#[rstest]
fn test_config_new_fields_default_values(config: ExecTesterConfig) {
    assert!(config.limit_time_in_force.is_none());
    assert!(config.stop_time_in_force.is_none());
}

#[rstest]
fn test_config_with_limit_time_in_force_builder() {
    let config = ExecTesterConfig::builder()
        .limit_time_in_force(TimeInForce::Ioc)
        .build()
        .unwrap();
    assert_eq!(config.limit_time_in_force, Some(TimeInForce::Ioc));
}

#[rstest]
fn test_config_with_stop_time_in_force_builder() {
    let config = ExecTesterConfig::builder()
        .stop_time_in_force(TimeInForce::Day)
        .build()
        .unwrap();
    assert_eq!(config.stop_time_in_force, Some(TimeInForce::Day));
}

#[rstest]
fn test_submit_limit_order_with_limit_time_in_force(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
) {
    config.limit_time_in_force = Some(TimeInForce::Ioc);
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache);
    tester.instrument = Some(instrument);

    let result = tester.submit_limit_order(OrderSide::Buy, Price::from("3000.0"));

    assert!(result.is_ok());
    let order = tester.buy_order.unwrap();
    assert_eq!(order.time_in_force(), TimeInForce::Ioc);
    assert!(order.expire_time().is_none());
}

#[rstest]
fn test_submit_limit_order_limit_time_in_force_overrides_expire(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
) {
    // limit_time_in_force takes priority over order_expire_time_delta_mins
    config.limit_time_in_force = Some(TimeInForce::Day);
    config.order_expire_time_delta_mins = Some(30);
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache);
    tester.instrument = Some(instrument);

    let result = tester.submit_limit_order(OrderSide::Buy, Price::from("3000.0"));

    assert!(result.is_ok());
    let order = tester.buy_order.unwrap();
    assert_eq!(order.time_in_force(), TimeInForce::Day);
    assert!(order.expire_time().is_none());
}

#[rstest]
fn test_submit_stop_order_with_stop_time_in_force(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
) {
    config.enable_stop_buys = true;
    config.stop_time_in_force = Some(TimeInForce::Day);
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache);
    tester.instrument = Some(instrument);

    let result = tester.submit_stop_order(OrderSide::Buy, Price::from("3200.0"), None);

    assert!(result.is_ok());
    let order = tester.buy_stop_order.unwrap();
    assert_eq!(order.time_in_force(), TimeInForce::Day);
    assert!(order.expire_time().is_none());
}

#[rstest]
fn test_submit_stop_order_stop_time_in_force_overrides_expire(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
) {
    config.enable_stop_buys = true;
    config.stop_time_in_force = Some(TimeInForce::Ioc);
    config.order_expire_time_delta_mins = Some(30);
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache);
    tester.instrument = Some(instrument);

    let result = tester.submit_stop_order(OrderSide::Buy, Price::from("3200.0"), None);

    assert!(result.is_ok());
    let order = tester.buy_stop_order.unwrap();
    assert_eq!(order.time_in_force(), TimeInForce::Ioc);
    assert!(order.expire_time().is_none());
}

#[rstest]
fn test_config_limit_aggressive_default() {
    let config = ExecTesterConfig::default();
    assert!(!config.limit_aggressive);
}

#[rstest]
fn test_config_limit_aggressive_builder() {
    let config = ExecTesterConfig::builder()
        .limit_aggressive(true)
        .build()
        .unwrap();
    assert!(config.limit_aggressive);
}

#[rstest]
fn test_config_test_modify_rejected_default() {
    let config = ExecTesterConfig::default();
    assert!(!config.test_modify_rejected);
}

#[rstest]
fn test_config_test_modify_rejected_builder() {
    let config = ExecTesterConfig::builder()
        .test_modify_rejected(true)
        .build()
        .unwrap();
    assert!(config.test_modify_rejected);
}

#[rstest]
fn test_config_trigger_limit_order_maintenance_once_builder() {
    let config = ExecTesterConfig::builder()
        .modify_orders_to_maintain_tob_offset(true)
        .trigger_limit_order_maintenance_once(true)
        .build()
        .unwrap();
    assert!(config.trigger_limit_order_maintenance_once);
}

#[rstest]
#[case::buy(OrderSide::Buy, "0.001", "0.350", "0.351", Some(("0.020", "0.010")))]
#[case::buy_zero_minimum(OrderSide::Buy, "0", "0.350", "0.351", Some(("0.020", "0.010")))]
#[case::sell(OrderSide::Sell, "0.001", "0.649", "0.650", Some(("0.980", "0.990")))]
#[case::buy_no_passive_price(OrderSide::Buy, "0.001", "0.001", "0.002", None)]
#[case::sell_no_passive_price(OrderSide::Sell, "0.001", "0.998", "0.999", None)]
fn test_one_shot_limit_clamps_to_instrument_tick_scheme(
    mut config: ExecTesterConfig,
    #[case] side: OrderSide,
    #[case] min_price: &str,
    #[case] bid: &str,
    #[case] ask: &str,
    #[case] expected_prices: Option<(&str, &str)>,
) {
    let mut binary = binary_option();
    binary.min_price = Some(Price::from(min_price));
    binary.max_price = Some(Price::from("0.999"));
    binary.tick_scheme = Some(Ustr::from("FIXED_PRECISION_2"));
    let instrument = InstrumentAny::BinaryOption(binary);
    config.instrument_id = instrument.id();
    config.order_qty = Quantity::from("1.00");
    config.enable_limit_buys = side == OrderSide::Buy;
    config.enable_limit_sells = side == OrderSide::Sell;
    config.modify_orders_to_maintain_tob_offset = true;
    config.trigger_limit_order_maintenance_once = true;
    config.clamp_to_instrument_price_range = true;
    config.use_post_only = true;
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache.clone());
    DataActor::on_start(&mut tester).unwrap();
    let saver = capture_risk_commands();

    tester.maintain_orders(Price::from(bid), Price::from(ask));

    let commands = saver.get_messages();

    match expected_prices {
        Some((initial, updated)) => {
            let [TradingCommand::SubmitOrder(order)] = commands.as_slice() else {
                panic!("expected one order, received {commands:?}");
            };

            assert_eq!(order.order_init.order_side, side);
            assert_eq!(order.order_init.price, Some(Price::from(initial)));
            assert!(order.order_init.post_only);

            let order_id = order.order_init.client_order_id;
            accept_order(&mut tester, &cache, order_id, "V-ORIGINAL");

            let modifies = modify_orders(&saver);

            let [modify] = modifies.as_slice() else {
                panic!("expected one modify, received {modifies:?}");
            };

            assert_eq!(modify.client_order_id, order_id);
            assert_eq!(modify.price, Some(Price::from(updated)));
        }
        None => assert!(commands.is_empty(), "unexpected commands: {commands:?}"),
    }
}

#[rstest]
#[case::buy(OrderSide::Buy, ("0.015", "0.025"), ("0.035", "0.045"), "0.030", "0.020")]
#[case::sell(OrderSide::Sell, ("0.975", "0.985"), ("0.955", "0.965"), "0.970", "0.980")]
fn test_one_shot_limit_retries_when_quote_leaves_room_to_reprice(
    mut config: ExecTesterConfig,
    #[case] side: OrderSide,
    #[case] blocked_quote: (&str, &str),
    #[case] tradable_quote: (&str, &str),
    #[case] initial_price: &str,
    #[case] updated_price: &str,
    #[values(false, true)] cancel_replace: bool,
) {
    let mut binary = binary_option();
    binary.min_price = Some(Price::from("0.001"));
    binary.max_price = Some(Price::from("0.999"));
    binary.tick_scheme = Some(Ustr::from("FIXED_PRECISION_2"));
    let instrument = InstrumentAny::BinaryOption(binary);
    config.instrument_id = instrument.id();
    config.order_qty = Quantity::from("1.00");
    config.enable_limit_buys = side == OrderSide::Buy;
    config.enable_limit_sells = side == OrderSide::Sell;
    config.modify_orders_to_maintain_tob_offset = !cancel_replace;
    config.cancel_replace_orders_to_maintain_tob_offset = cancel_replace;
    config.trigger_limit_order_maintenance_once = true;
    config.tob_offset_ticks = 5;
    config.use_post_only = true;
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache.clone());
    DataActor::on_start(&mut tester).unwrap();

    let risk_saver = capture_risk_commands();
    let exec_saver = capture_exec_commands();
    tester.maintain_orders(Price::from(blocked_quote.0), Price::from(blocked_quote.1));
    assert!(risk_saver.get_messages().is_empty());
    assert!(exec_saver.get_messages().is_empty());

    tester.maintain_orders(Price::from(tradable_quote.0), Price::from(tradable_quote.1));
    let submissions = submit_orders(&risk_saver);

    let [initial] = submissions.as_slice() else {
        panic!("expected one initial submission, received {submissions:?}");
    };

    assert_eq!(initial.order_init.price, Some(Price::from(initial_price)));
    let original_id = initial.client_order_id;

    accept_order(&mut tester, &cache, original_id, "V-ORIGINAL");

    let updated_price = Price::from(updated_price);

    let accepted_id = if cancel_replace {
        assert_eq!(cancel_order_ids(&exec_saver), vec![original_id]);
        cancel_order(&mut tester, &cache, original_id);
        let submissions = submit_orders(&risk_saver);

        let [_, replacement] = submissions.as_slice() else {
            panic!("expected one replacement, received {submissions:?}");
        };

        assert_eq!(replacement.order_init.price, Some(updated_price));
        accept_order(
            &mut tester,
            &cache,
            replacement.client_order_id,
            "V-REPLACEMENT",
        );
        replacement.client_order_id
    } else {
        let modifications = modify_orders(&risk_saver);

        let [amendment] = modifications.as_slice() else {
            panic!("expected one amendment, received {modifications:?}");
        };

        assert_eq!(amendment.client_order_id, original_id);
        assert_eq!(amendment.price, Some(updated_price));
        update_order(&mut tester, &cache, original_id, updated_price);
        original_id
    };

    let order = tracked_limit_order(&tester, side);
    assert_eq!(order.client_order_id(), accepted_id);
    assert_eq!(order.price(), Some(updated_price));
    assert_eq!(order.status(), OrderStatus::Accepted);
    assert_eq!(
        limit_order_maintenance_state(&tester, side),
        LimitOrderMaintenanceState::Completed,
    );
}

#[rstest]
fn test_config_trigger_limit_order_maintenance_once_requires_mode() {
    let result = ExecTesterConfig::builder()
        .trigger_limit_order_maintenance_once(true)
        .build();

    assert!(
        matches!(result, Err(ConfigError::RequiredOneOf { fields }) if fields == vec![
            "modify_orders_to_maintain_tob_offset".to_string(),
            "cancel_replace_orders_to_maintain_tob_offset".to_string(),
        ])
    );
}

#[rstest]
fn test_config_trigger_limit_order_maintenance_once_rejects_conflicting_modes() {
    let result = ExecTesterConfig::builder()
        .modify_orders_to_maintain_tob_offset(true)
        .cancel_replace_orders_to_maintain_tob_offset(true)
        .trigger_limit_order_maintenance_once(true)
        .build();

    assert!(
        matches!(result, Err(ConfigError::MutuallyExclusiveFields { fields }) if fields == vec![
            "modify_orders_to_maintain_tob_offset".to_string(),
            "cancel_replace_orders_to_maintain_tob_offset".to_string(),
        ])
    );
}

#[rstest]
fn test_config_trigger_limit_order_maintenance_once_requires_limit_side() {
    let result = ExecTesterConfig::builder()
        .enable_limit_buys(false)
        .enable_limit_sells(false)
        .modify_orders_to_maintain_tob_offset(true)
        .trigger_limit_order_maintenance_once(true)
        .build();

    assert!(
        matches!(result, Err(ConfigError::Dependency { field, .. }) if field
        == "trigger_limit_order_maintenance_once")
    );
}

#[rstest]
#[case::batch(true, false, false)]
#[case::brackets(false, true, false)]
#[case::modify_rejected(false, false, true)]
fn test_config_trigger_limit_order_maintenance_once_rejects_incompatible_config(
    #[case] batch_submit_limit_pair: bool,
    #[case] enable_brackets: bool,
    #[case] test_modify_rejected: bool,
) {
    let result = ExecTesterConfig::builder()
        .batch_submit_limit_pair(batch_submit_limit_pair)
        .enable_brackets(enable_brackets)
        .test_modify_rejected(test_modify_rejected)
        .modify_orders_to_maintain_tob_offset(true)
        .trigger_limit_order_maintenance_once(true)
        .build();

    assert!(matches!(
        result,
        Err(ConfigError::MutuallyExclusiveFields { .. })
    ));
}

#[rstest]
fn test_exec_tester_modify_rejected_attempted_starts_false(config: ExecTesterConfig) {
    let tester = ExecTester::new(config);
    assert!(!tester.modify_rejected_attempted);
}

#[rstest]
fn test_limit_order_is_one_shot_default_false(config: ExecTesterConfig) {
    let tester = ExecTester::new(config);
    assert!(!tester.limit_order_is_one_shot());
}

#[rstest]
#[case::ioc(TimeInForce::Ioc)]
#[case::fok(TimeInForce::Fok)]
fn test_limit_order_is_one_shot_for_terminal_tifs(
    mut config: ExecTesterConfig,
    #[case] time_in_force: TimeInForce,
) {
    config.limit_time_in_force = Some(time_in_force);
    let tester = ExecTester::new(config);
    assert!(tester.limit_order_is_one_shot());
}

#[rstest]
fn test_limit_order_is_one_shot_for_reject_post_only(mut config: ExecTesterConfig) {
    config.test_reject_post_only = true;
    let tester = ExecTester::new(config);
    assert!(tester.limit_order_is_one_shot());
}

#[rstest]
fn test_limit_order_is_one_shot_for_aggressive_limit(mut config: ExecTesterConfig) {
    config.limit_aggressive = true;
    let tester = ExecTester::new(config);
    assert!(tester.limit_order_is_one_shot());
}

#[rstest]
fn test_limit_order_is_one_shot_for_gtd_delta(mut config: ExecTesterConfig) {
    config.order_expire_time_delta_mins = Some(30);
    let tester = ExecTester::new(config);
    assert!(tester.limit_order_is_one_shot());
}

#[rstest]
fn test_stop_order_is_one_shot_default_false(config: ExecTesterConfig) {
    let tester = ExecTester::new(config);
    assert!(!tester.stop_order_is_one_shot());
}

#[rstest]
#[case::ioc(TimeInForce::Ioc)]
#[case::fok(TimeInForce::Fok)]
fn test_stop_order_is_one_shot_for_terminal_tifs(
    mut config: ExecTesterConfig,
    #[case] time_in_force: TimeInForce,
) {
    config.stop_time_in_force = Some(time_in_force);
    let tester = ExecTester::new(config);
    assert!(tester.stop_order_is_one_shot());
}

#[rstest]
fn test_stop_order_is_one_shot_for_gtd_delta(mut config: ExecTesterConfig) {
    config.order_expire_time_delta_mins = Some(30);
    let tester = ExecTester::new(config);
    assert!(tester.stop_order_is_one_shot());
}

#[rstest]
fn test_stop_order_is_one_shot_for_trailing_stop(mut config: ExecTesterConfig) {
    config.stop_order_type = OrderType::TrailingStopMarket;
    let tester = ExecTester::new(config);
    assert!(tester.stop_order_is_one_shot());
}

#[rstest]
fn test_maintain_limit_ioc_does_not_resubmit_after_rejection(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
) {
    config.enable_limit_buys = true;
    config.enable_limit_sells = false;
    config.limit_time_in_force = Some(TimeInForce::Ioc);
    config.tob_offset_ticks = 5;
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache.clone());
    tester.price_offset = Some(tester.get_price_offset(&instrument));
    tester.instrument = Some(instrument);
    let risk_saver = capture_risk_commands();

    tester.maintain_orders(Price::from("3000.0"), Price::from("3001.0"));
    let buy_id = tester.buy_order.as_ref().unwrap().client_order_id();
    apply_rejected_in_cache(&cache, buy_id);
    tester.maintain_orders(Price::from("3000.0"), Price::from("3001.0"));

    let submits = submit_orders(&risk_saver);
    assert_eq!(submits.len(), 1, "IOC limit should submit once");
    assert_eq!(
        tester.buy_order.as_ref().unwrap().status(),
        OrderStatus::Rejected,
    );
}

#[rstest]
fn test_maintain_stop_ioc_does_not_resubmit_after_rejection(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
) {
    config.enable_limit_buys = false;
    config.enable_limit_sells = false;
    config.enable_stop_buys = true;
    config.stop_order_type = OrderType::StopMarket;
    config.stop_time_in_force = Some(TimeInForce::Ioc);
    config.stop_offset_ticks = 5;
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache.clone());
    tester.instrument = Some(instrument);
    let risk_saver = capture_risk_commands();

    tester.maintain_orders(Price::from("3000.0"), Price::from("3001.0"));
    let buy_id = tester.buy_stop_order.as_ref().unwrap().client_order_id();
    apply_rejected_in_cache(&cache, buy_id);
    tester.maintain_orders(Price::from("3000.0"), Price::from("3001.0"));

    let submits = submit_orders(&risk_saver);
    assert_eq!(submits.len(), 1, "IOC stop should submit once");
    assert_eq!(
        tester.buy_stop_order.as_ref().unwrap().status(),
        OrderStatus::Rejected,
    );
}

#[rstest]
fn test_maintain_stop_gtc_does_not_resubmit_after_rejection(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
) {
    // A rejected GTC stop must not resubmit (would churn the venue)
    config.enable_limit_buys = false;
    config.enable_limit_sells = false;
    config.enable_stop_buys = true;
    config.stop_order_type = OrderType::StopMarket;
    config.stop_offset_ticks = 5;
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache.clone());
    tester.instrument = Some(instrument);
    let risk_saver = capture_risk_commands();

    tester.maintain_orders(Price::from("3000.0"), Price::from("3001.0"));
    let buy_id = tester.buy_stop_order.as_ref().unwrap().client_order_id();
    apply_rejected_in_cache(&cache, buy_id);
    tester.maintain_orders(Price::from("3000.0"), Price::from("3001.0"));

    let submits = submit_orders(&risk_saver);
    assert_eq!(submits.len(), 1, "rejected GTC stop should not resubmit");
    assert_eq!(
        tester.buy_stop_order.as_ref().unwrap().status(),
        OrderStatus::Rejected,
    );
}

#[rstest]
#[case::buy(OrderSide::Buy, "3001.0", "3002.0", "3002.0", "3003.0")]
#[case::sell(OrderSide::Sell, "2999.0", "3000.0", "2998.0", "2999.0")]
fn test_limit_cancel_replace_guard_fires_once(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
    #[case] side: OrderSide,
    #[case] second_bid: &str,
    #[case] second_ask: &str,
    #[case] third_bid: &str,
    #[case] third_ask: &str,
) {
    config.enable_limit_buys = side == OrderSide::Buy;
    config.enable_limit_sells = side == OrderSide::Sell;
    config.cancel_replace_orders_to_maintain_tob_offset = true;
    config.tob_offset_ticks = 5;
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache.clone());
    tester.price_offset = Some(tester.get_price_offset(&instrument));
    tester.instrument = Some(instrument);

    tester.maintain_orders(Price::from("3000.0"), Price::from("3001.0"));
    let first_id = tracked_limit_order(&tester, side).client_order_id();
    let exec_saver = capture_exec_commands();
    let risk_saver = capture_risk_commands();
    accept_order(&mut tester, &cache, first_id, "V-FIRST");

    tester.maintain_orders(Price::from(second_bid), Price::from(second_ask));
    assert_eq!(
        tracked_limit_order(&tester, side).client_order_id(),
        first_id
    );
    assert_eq!(cancel_order_ids(&exec_saver), vec![first_id]);
    assert!(submit_orders(&risk_saver).is_empty());

    cancel_order(&mut tester, &cache, first_id);
    let replacement_id = tracked_limit_order(&tester, side).client_order_id();
    accept_order(&mut tester, &cache, replacement_id, "V-REPLACEMENT");
    tester.maintain_orders(Price::from(third_bid), Price::from(third_ask));

    let submits = submit_orders(&risk_saver);
    assert_ne!(replacement_id, first_id);
    assert_eq!(cancel_order_ids(&exec_saver), vec![first_id]);
    assert_eq!(submits.len(), 1, "expected one replacement SubmitOrder");
    assert_eq!(submits[0].client_order_id, replacement_id);
    assert_eq!(
        limit_order_maintenance_state(&tester, side),
        LimitOrderMaintenanceState::Completed,
    );
}

#[rstest]
#[case::buy(OrderSide::Buy, ("3001.0", "3002.0"), ("3002.0", "3003.0"))]
#[case::sell(OrderSide::Sell, ("2999.0", "3000.0"), ("2998.0", "2999.0"))]
fn test_stop_cancel_replace_waits_for_acknowledgment_once(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
    #[case] side: OrderSide,
    #[values(OrderType::StopMarket, OrderType::StopLimit)] stop_order_type: OrderType,
    #[case] second_quote: (&str, &str),
    #[case] third_quote: (&str, &str),
) {
    config.enable_limit_buys = false;
    config.enable_limit_sells = false;
    config.enable_stop_buys = side == OrderSide::Buy;
    config.enable_stop_sells = side == OrderSide::Sell;
    config.cancel_replace_stop_orders_to_maintain_offset = true;
    config.stop_order_type = stop_order_type;
    config.stop_limit_offset_ticks = Some(3);
    config.stop_offset_ticks = 5;
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache.clone());
    tester.instrument = Some(instrument);

    tester.maintain_orders(Price::from("3000.0"), Price::from("3001.0"));
    let first_id = tracked_stop_order(&tester, side).client_order_id();
    ack_order_in_cache(&cache, first_id, "V-FIRST");
    let exec_saver = capture_exec_commands();
    let risk_saver = capture_risk_commands();

    tester.maintain_orders(Price::from(second_quote.0), Price::from(second_quote.1));
    let canceled = OrderCanceledSpec::builder()
        .client_order_id(first_id)
        .build();
    let unrelated = OrderCanceledSpec::builder()
        .client_order_id(ClientOrderId::from("UNRELATED"))
        .build();
    tester.on_order_canceled(&unrelated);
    for _ in 0..3 {
        tester.maintain_orders(Price::from(third_quote.0), Price::from(third_quote.1));
    }

    assert_eq!(
        tracked_stop_order(&tester, side).client_order_id(),
        first_id
    );
    assert_eq!(cancel_order_ids(&exec_saver), vec![first_id]);
    assert!(submit_orders(&risk_saver).is_empty());

    cancel_order(&mut tester, &cache, first_id);
    tester.on_order_canceled(&canceled);
    let replacement_id = tracked_stop_order(&tester, side).client_order_id();
    ack_order_in_cache(&cache, replacement_id, "V-REPLACEMENT");
    tester.maintain_orders(Price::from(third_quote.0), Price::from(third_quote.1));

    let submits = submit_orders(&risk_saver);
    assert_ne!(replacement_id, first_id);
    assert_eq!(cancel_order_ids(&exec_saver), vec![first_id]);
    assert_eq!(submits.len(), 1, "expected one replacement SubmitOrder");
    assert_eq!(submits[0].client_order_id, replacement_id);
    assert_eq!(submits[0].order_init.order_type, stop_order_type);
    assert_eq!(submits[0].order_init.order_side, side);
    assert_eq!(submits[0].order_init.quantity, Quantity::from("0.001"));

    let (trigger, price) = match side {
        OrderSide::Buy => (Price::from("3003.05"), Price::from("3003.08")),
        OrderSide::Sell => (Price::from("2997.95"), Price::from("2997.92")),
    };

    assert_eq!(submits[0].order_init.trigger_price, Some(trigger));
    assert_eq!(
        submits[0].order_init.price,
        (stop_order_type == OrderType::StopLimit).then_some(price)
    );
    assert_eq!(
        cache.borrow().order(&first_id).unwrap().status(),
        OrderStatus::Canceled
    );
    assert!(
        stop_cancel_replace_attempted(&tester, side),
        "stop cancel-replace guard should be consumed",
    );

    cancel_order(&mut tester, &cache, replacement_id);
    tester.maintain_orders(Price::from(third_quote.0), Price::from(third_quote.1));
    let next_id = tracked_stop_order(&tester, side).client_order_id();
    assert_ne!(next_id, replacement_id);
    ack_order_in_cache(&cache, next_id, "V-NEXT");
    tester.maintain_orders(Price::from(second_quote.0), Price::from(second_quote.1));

    let submits = submit_orders(&risk_saver);
    assert_eq!(cancel_order_ids(&exec_saver), vec![first_id]);
    assert_eq!(submits.len(), 2);
    assert_eq!(submits[1].client_order_id, next_id);
    assert_eq!(submits[1].order_init.order_type, stop_order_type);
    assert_eq!(submits[1].order_init.order_side, side);
    assert_eq!(submits[1].order_init.quantity, Quantity::from("0.001"));
    assert_eq!(submits[1].order_init.trigger_price, Some(trigger));
    assert_eq!(
        submits[1].order_init.price,
        (stop_order_type == OrderType::StopLimit).then_some(price)
    );
}

#[rstest]
#[case::buy(OrderSide::Buy, "3001.0", "3002.0")]
#[case::sell(OrderSide::Sell, "2999.0", "3000.0")]
fn test_stop_cancel_replace_rejection_abandons_replacement(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
    #[case] side: OrderSide,
    #[values(TimeInForce::Gtc, TimeInForce::Ioc)] time_in_force: TimeInForce,
    #[case] next_bid: &str,
    #[case] next_ask: &str,
) {
    config.enable_limit_buys = false;
    config.enable_limit_sells = false;
    config.enable_stop_buys = side == OrderSide::Buy;
    config.enable_stop_sells = side == OrderSide::Sell;
    config.cancel_replace_stop_orders_to_maintain_offset = true;
    config.stop_offset_ticks = 5;
    config.stop_time_in_force = Some(time_in_force);
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache.clone());
    tester.instrument = Some(instrument);
    tester.maintain_orders(Price::from("3000.0"), Price::from("3001.0"));
    let original_id = tracked_stop_order(&tester, side).client_order_id();
    ack_order_in_cache(&cache, original_id, "V-ORIGINAL");
    let exec_saver = capture_exec_commands();
    let risk_saver = capture_risk_commands();

    tester.maintain_orders(Price::from(next_bid), Price::from(next_ask));
    let order = tracked_stop_order(&tester, side);
    let rejected = OrderCancelRejectedSpec::builder()
        .trader_id(order.trader_id())
        .strategy_id(order.strategy_id())
        .instrument_id(order.instrument_id())
        .client_order_id(original_id)
        .build();
    cache
        .borrow_mut()
        .update_order(&OrderEventAny::CancelRejected(rejected))
        .unwrap();
    tester.on_order_cancel_rejected(rejected);
    for _ in 0..3 {
        tester.maintain_orders(Price::from(next_bid), Price::from(next_ask));
    }

    assert!(submit_orders(&risk_saver).is_empty());

    cancel_order(&mut tester, &cache, original_id);
    tester.maintain_orders(Price::from(next_bid), Price::from(next_ask));
    if time_in_force == TimeInForce::Gtc {
        let replenished_id = tracked_stop_order(&tester, side).client_order_id();
        assert_ne!(replenished_id, original_id);
        ack_order_in_cache(&cache, replenished_id, "V-REPLENISHED");
        tester.maintain_orders(Price::from("3004.0"), Price::from("3005.0"));
    }

    let submits = submit_orders(&risk_saver);
    assert_eq!(cancel_order_ids(&exec_saver), vec![original_id]);
    assert_eq!(
        submits.len(),
        usize::from(time_in_force == TimeInForce::Gtc)
    );

    if let Some(submit) = submits.first() {
        assert_ne!(submit.client_order_id, original_id);
        assert_eq!(
            tracked_stop_order(&tester, side).client_order_id(),
            submit.client_order_id
        );
        assert_eq!(submit.order_init.order_type, OrderType::StopMarket);
        assert_eq!(submit.order_init.order_side, side);
        assert_eq!(submit.order_init.quantity, Quantity::from("0.001"));

        let expected_trigger = match side {
            OrderSide::Buy => Price::from("3002.05"),
            OrderSide::Sell => Price::from("2998.95"),
        };

        assert_eq!(submit.order_init.trigger_price, Some(expected_trigger));
        assert_eq!(submit.order_init.price, None);
        assert_eq!(submit.order_init.time_in_force, TimeInForce::Gtc);
    } else {
        assert_eq!(
            tracked_stop_order(&tester, side).client_order_id(),
            original_id
        );
    }

    assert!(stop_cancel_replace_attempted(&tester, side));
}

#[rstest]
#[case::buy(OrderSide::Buy, "3001.0", "3002.0")]
#[case::sell(OrderSide::Sell, "2999.0", "3000.0")]
fn test_stop_cancel_replace_terminal_order_abandons_replacement(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
    #[case] side: OrderSide,
    #[values(OrderStatus::Filled, OrderStatus::Expired)] status: OrderStatus,
    #[case] next_bid: &str,
    #[case] next_ask: &str,
) {
    config.enable_limit_buys = false;
    config.enable_limit_sells = false;
    config.enable_stop_buys = side == OrderSide::Buy;
    config.enable_stop_sells = side == OrderSide::Sell;
    config.cancel_replace_stop_orders_to_maintain_offset = true;
    config.stop_offset_ticks = 5;
    config.stop_time_in_force = Some(TimeInForce::Ioc);
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache.clone());
    tester.instrument = Some(instrument.clone());
    tester.maintain_orders(Price::from("3000.0"), Price::from("3001.0"));
    let original_id = tracked_stop_order(&tester, side).client_order_id();
    ack_order_in_cache(&cache, original_id, "V-ORIGINAL");
    let exec_saver = capture_exec_commands();
    let risk_saver = capture_risk_commands();

    tester.maintain_orders(Price::from(next_bid), Price::from(next_ask));
    let order = tracked_stop_order(&tester, side).clone();

    match status {
        OrderStatus::Filled => fill_order(
            &mut tester,
            &cache,
            original_id,
            &instrument,
            order.quantity(),
            Price::from("3000.5"),
        ),
        OrderStatus::Expired => {
            let expired = OrderExpiredSpec::builder()
                .trader_id(order.trader_id())
                .strategy_id(order.strategy_id())
                .instrument_id(order.instrument_id())
                .client_order_id(original_id)
                .build();
            cache
                .borrow_mut()
                .update_order(&OrderEventAny::Expired(expired))
                .unwrap();
            tester.on_order_expired(expired);
        }
        _ => unreachable!(),
    }

    let canceled = OrderCanceledSpec::builder()
        .client_order_id(original_id)
        .build();
    tester.on_order_canceled(&canceled);
    tester.maintain_orders(Price::from(next_bid), Price::from(next_ask));

    assert_eq!(cache.borrow().order(&original_id).unwrap().status(), status);
    assert_eq!(cancel_order_ids(&exec_saver), vec![original_id]);
    assert!(submit_orders(&risk_saver).is_empty());
    assert_eq!(
        tracked_stop_order(&tester, side).client_order_id(),
        original_id
    );
}

#[rstest]
#[case::buy(OrderSide::Buy, "3001.0", "3002.0")]
#[case::sell(OrderSide::Sell, "2999.0", "3000.0")]
fn test_stop_cancel_replace_shutdown_abandons_replacement(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
    #[case] side: OrderSide,
    #[case] next_bid: &str,
    #[case] next_ask: &str,
) {
    config.enable_limit_buys = false;
    config.enable_limit_sells = false;
    config.enable_stop_buys = side == OrderSide::Buy;
    config.enable_stop_sells = side == OrderSide::Sell;
    config.cancel_replace_stop_orders_to_maintain_offset = true;
    config.stop_offset_ticks = 5;
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache.clone());
    tester.instrument = Some(instrument);
    tester.maintain_orders(Price::from("3000.0"), Price::from("3001.0"));
    let original_id = tracked_stop_order(&tester, side).client_order_id();
    ack_order_in_cache(&cache, original_id, "V-ORIGINAL");
    let exec_saver = capture_exec_commands();
    let risk_saver = capture_risk_commands();

    tester.maintain_orders(Price::from(next_bid), Price::from(next_ask));
    tester.on_stop().unwrap();
    cancel_order(&mut tester, &cache, original_id);

    assert_eq!(cancel_order_ids(&exec_saver), vec![original_id]);
    assert!(submit_orders(&risk_saver).is_empty());
    assert_eq!(
        tracked_stop_order(&tester, side).client_order_id(),
        original_id
    );
}

#[rstest]
#[case::buy(OrderSide::Buy, ("3001.0", "3002.0"))]
#[case::sell(OrderSide::Sell, ("2999.0", "3000.0"))]
fn test_stop_cancel_replace_reconciliation_cancel_keeps_replacement_pending(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
    #[case] side: OrderSide,
    #[case] next_quote: (&str, &str),
    #[values(None, Some("USER_REQUESTED"))] reason: Option<&str>,
) {
    config.enable_limit_buys = false;
    config.enable_limit_sells = false;
    config.enable_stop_buys = side == OrderSide::Buy;
    config.enable_stop_sells = side == OrderSide::Sell;
    config.cancel_replace_stop_orders_to_maintain_offset = true;
    config.stop_offset_ticks = 5;
    config.stop_time_in_force = Some(TimeInForce::Gtc);
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache.clone());
    tester.instrument = Some(instrument);
    tester.maintain_orders(Price::from("3000.0"), Price::from("3001.0"));
    let original_id = tracked_stop_order(&tester, side).client_order_id();
    ack_order_in_cache(&cache, original_id, "V-ORIGINAL");
    let exec_saver = capture_exec_commands();
    let risk_saver = capture_risk_commands();

    tester.maintain_orders(Price::from(next_quote.0), Price::from(next_quote.1));
    let order = tracked_stop_order(&tester, side);
    let canceled = OrderCanceledSpec::builder()
        .trader_id(order.trader_id())
        .strategy_id(order.strategy_id())
        .instrument_id(order.instrument_id())
        .client_order_id(original_id)
        .reconciliation(true)
        .maybe_reason(reason.map(Ustr::from))
        .build();
    cache
        .borrow_mut()
        .update_order(&OrderEventAny::Canceled(canceled))
        .unwrap();
    tester.on_order_canceled(&canceled);
    for _ in 0..3 {
        tester.maintain_orders(Price::from(next_quote.0), Price::from(next_quote.1));
    }

    assert_eq!(cancel_order_ids(&exec_saver), vec![original_id]);
    assert!(submit_orders(&risk_saver).is_empty());
    assert_eq!(
        tracked_stop_order(&tester, side).client_order_id(),
        original_id
    );
    assert_eq!(
        cache.borrow().order(&original_id).unwrap().status(),
        OrderStatus::Canceled
    );
    assert!(stop_cancel_replace_attempted(&tester, side));
}

#[rstest]
#[case::buy_partial(OrderSide::Buy, ("3001.0", "3002.0"), "0.004", OrderStatus::Canceled)]
#[case::buy_full(OrderSide::Buy, ("3001.0", "3002.0"), "0.010", OrderStatus::Filled)]
#[case::sell_partial(OrderSide::Sell, ("2999.0", "3000.0"), "0.004", OrderStatus::Canceled)]
#[case::sell_full(OrderSide::Sell, ("2999.0", "3000.0"), "0.010", OrderStatus::Filled)]
fn test_stop_cancel_replace_reconciliation_cancel_late_fill(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
    #[case] side: OrderSide,
    #[case] next_quote: (&str, &str),
    #[case] fill_qty: &str,
    #[case] expected_status: OrderStatus,
) {
    config.enable_limit_buys = false;
    config.enable_limit_sells = false;
    config.enable_stop_buys = side == OrderSide::Buy;
    config.enable_stop_sells = side == OrderSide::Sell;
    config.cancel_replace_stop_orders_to_maintain_offset = true;
    config.order_qty = Quantity::from("0.010");
    config.stop_order_type = OrderType::StopLimit;
    config.stop_offset_ticks = 5;
    config.stop_limit_offset_ticks = Some(3);
    config.stop_time_in_force = Some(TimeInForce::Gtc);
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache.clone());
    tester.instrument = Some(instrument.clone());
    tester.maintain_orders(Price::from("3000.0"), Price::from("3001.0"));
    let original_id = tracked_stop_order(&tester, side).client_order_id();
    ack_order_in_cache(&cache, original_id, "V-ORIGINAL");
    let exec_saver = capture_exec_commands();
    let risk_saver = capture_risk_commands();

    tester.maintain_orders(Price::from(next_quote.0), Price::from(next_quote.1));
    let order = tracked_stop_order(&tester, side).clone();
    let canceled = OrderCanceledSpec::builder()
        .trader_id(order.trader_id())
        .strategy_id(order.strategy_id())
        .instrument_id(order.instrument_id())
        .client_order_id(original_id)
        .reconciliation(true)
        .build();
    cache
        .borrow_mut()
        .update_order(&OrderEventAny::Canceled(canceled))
        .unwrap();
    tester.on_order_canceled(&canceled);
    let fill_qty = Quantity::from(fill_qty);
    fill_order(
        &mut tester,
        &cache,
        original_id,
        &instrument,
        fill_qty,
        order.price().unwrap(),
    );

    for _ in 0..3 {
        tester.maintain_orders(Price::from(next_quote.0), Price::from(next_quote.1));
    }

    let submits = submit_orders(&risk_saver);
    assert_eq!(
        cache.borrow().order(&original_id).unwrap().status(),
        expected_status
    );
    assert_eq!(
        cache.borrow().order(&original_id).unwrap().filled_qty(),
        fill_qty
    );

    let expected_leaves = if expected_status == OrderStatus::Filled {
        Quantity::from("0.000")
    } else {
        Quantity::from("0.006")
    };

    assert_eq!(
        cache.borrow().order(&original_id).unwrap().leaves_qty(),
        expected_leaves
    );
    assert_eq!(cancel_order_ids(&exec_saver), vec![original_id]);
    assert_eq!(
        submits.len(),
        usize::from(expected_status == OrderStatus::Filled)
    );

    if let Some(submit) = submits.first() {
        assert_ne!(submit.client_order_id, original_id);
        assert_eq!(
            tracked_stop_order(&tester, side).client_order_id(),
            submit.client_order_id
        );
        assert_eq!(submit.order_init.order_type, OrderType::StopLimit);
        assert_eq!(submit.order_init.order_side, side);
        assert_eq!(submit.order_init.quantity, Quantity::from("0.010"));

        let (trigger, price) = match side {
            OrderSide::Buy => (Price::from("3002.05"), Price::from("3002.08")),
            OrderSide::Sell => (Price::from("2998.95"), Price::from("2998.92")),
        };

        assert_eq!(submit.order_init.trigger_price, Some(trigger));
        assert_eq!(submit.order_init.price, Some(price));
        assert_eq!(submit.order_init.time_in_force, TimeInForce::Gtc);
    } else {
        assert_eq!(
            tracked_stop_order(&tester, side).client_order_id(),
            original_id
        );
    }
}

// `limit_aggressive` flips BUY pricing to cross the spread (place at/above ask).
#[rstest]
#[case::aggressive(true, false)]
#[case::reject_post_only(false, true)]
fn test_maintain_buy_orders_crosses_ask(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
    #[case] aggressive: bool,
    #[case] reject_post_only: bool,
) {
    config.limit_aggressive = aggressive;
    config.test_reject_post_only = reject_post_only;
    config.tob_offset_ticks = 5;
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache);
    tester.price_offset = Some(tester.get_price_offset(&instrument));
    tester.instrument = Some(instrument);

    let best_bid = Price::from("3000.0");
    let best_ask = Price::from("3001.0");
    tester.maintain_orders(best_bid, best_ask);

    let order = tester.buy_order.expect("buy order should be submitted");
    let price = order.price().expect("limit order has price");
    // Aggressive BUY: ask + 5 ticks at 0.01 increment.
    assert_eq!(price, Price::from("3001.05"));
    assert!(price >= best_ask, "expected {price} >= {best_ask}");
}

// `limit_aggressive` flips SELL pricing to cross the spread (place at/below bid).
#[rstest]
#[case::aggressive(true, false)]
#[case::reject_post_only(false, true)]
fn test_maintain_sell_orders_crosses_bid(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
    #[case] aggressive: bool,
    #[case] reject_post_only: bool,
) {
    config.limit_aggressive = aggressive;
    config.test_reject_post_only = reject_post_only;
    config.tob_offset_ticks = 5;
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache);
    tester.price_offset = Some(tester.get_price_offset(&instrument));
    tester.instrument = Some(instrument);

    let best_bid = Price::from("3000.0");
    let best_ask = Price::from("3001.0");
    // Disable the buy side so only the sell order maintenance runs.
    tester.config.enable_limit_buys = false;
    tester.maintain_orders(best_bid, best_ask);

    let order = tester.sell_order.expect("sell order should be submitted");
    let price = order.price().expect("limit order has price");
    // Aggressive SELL: bid - 5 ticks at 0.01 increment.
    assert_eq!(price, Price::from("2999.95"));
    assert!(price <= best_bid, "expected {price} <= {best_bid}");
}

// Default (passive) BUY pricing places below the bid, never crossing.
#[rstest]
fn test_maintain_buy_orders_passive_below_bid(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
) {
    config.tob_offset_ticks = 5;
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache);
    tester.price_offset = Some(tester.get_price_offset(&instrument));
    tester.instrument = Some(instrument);

    let best_bid = Price::from("3000.0");
    let best_ask = Price::from("3001.0");
    tester.maintain_orders(best_bid, best_ask);

    let order = tester.buy_order.expect("buy order should be submitted");
    let price = order.price().expect("limit order has price");
    // Passive BUY: bid - 5 ticks at 0.01 increment.
    assert_eq!(price, Price::from("2999.95"));
    assert!(price < best_bid, "expected {price} < {best_bid}");
}

// `limit_aggressive` combined with `limit_time_in_force=Ioc` produces an aggressive
// IOC limit order: the configuration that exercises TC-E13 (immediate-fill) and
// TC-E14 (when paired with a non-aggressive price, no-fill cancel).
#[rstest]
fn test_submit_limit_order_aggressive_ioc_carries_ioc_tif(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
) {
    config.limit_aggressive = true;
    config.limit_time_in_force = Some(TimeInForce::Ioc);
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache);
    tester.instrument = Some(instrument);

    tester
        .submit_limit_order(OrderSide::Buy, Price::from("3001.0"))
        .unwrap();

    let order = tester.buy_order.unwrap();
    assert_eq!(order.time_in_force(), TimeInForce::Ioc);
}

// FOK passthrough on the limit path (TC-E15 / TC-E16).
#[rstest]
fn test_submit_limit_order_fok_carries_fok_tif(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
) {
    config.limit_time_in_force = Some(TimeInForce::Fok);
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache);
    tester.instrument = Some(instrument);

    tester
        .submit_limit_order(OrderSide::Buy, Price::from("3000.0"))
        .unwrap();

    assert_eq!(tester.buy_order.unwrap().time_in_force(), TimeInForce::Fok,);
}

// DAY TIF passthrough: TC-E73 relies on the adapter denying DAY before the
// venue ever sees it. The tester's job is just to forward the configured TIF.
#[rstest]
fn test_submit_limit_order_day_tif_carries_day_tif(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
) {
    config.limit_time_in_force = Some(TimeInForce::Day);
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache);
    tester.instrument = Some(instrument);

    tester
        .submit_limit_order(OrderSide::Buy, Price::from("3000.0"))
        .unwrap();

    assert_eq!(tester.buy_order.unwrap().time_in_force(), TimeInForce::Day,);
}

// `test_modify_rejected` flips the one-shot guard the first time the maintain loop
// finds an accepted resting order. The order itself doesn't have to transition to
// ACCEPTED status in unit tests; we only verify the guard is consumed exactly once
// when there is an in-flight buy order.
#[rstest]
fn test_modify_rejected_one_shot_guard_consumed(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
) {
    config.test_modify_rejected = true;
    config.tob_offset_ticks = 5;
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache);
    tester.price_offset = Some(tester.get_price_offset(&instrument));
    tester.instrument = Some(instrument);

    let best_bid = Price::from("3000.0");
    let best_ask = Price::from("3001.0");

    // First call: submits the order; guard remains unset because the order is not
    // yet venue-acknowledged.
    tester.maintain_orders(best_bid, best_ask);
    assert!(tester.buy_order.is_some());
    assert!(!tester.modify_rejected_attempted);

    // Subsequent calls cannot flip the guard either, since the order has no
    // venue_order_id yet. This documents that the guard waits for venue acceptance.
    tester.maintain_orders(best_bid, best_ask);
    assert!(!tester.modify_rejected_attempted);
}

// Once a real `OrderAccepted` event has been applied to the cache, the next
// `maintain_orders` call should refresh the locally tracked clone, observe a
// non-empty `venue_order_id`, and consume the one-shot modify-rejected guard.
#[rstest]
fn test_modify_rejected_fires_after_cache_acceptance(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
) {
    config.test_modify_rejected = true;
    config.tob_offset_ticks = 5;
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache.clone());
    tester.price_offset = Some(tester.get_price_offset(&instrument));
    tester.instrument = Some(instrument);

    let best_bid = Price::from("3000.0");
    let best_ask = Price::from("3001.0");

    tester.maintain_orders(best_bid, best_ask);
    assert!(tester.buy_order.is_some());
    assert!(!tester.modify_rejected_attempted);

    // Simulate the venue acknowledging the order. This puts the canonical
    // accepted state in the cache; the tester's stored `buy_order` is still
    // the pre-submit clone.
    let buy_id = tester.buy_order.as_ref().unwrap().client_order_id();
    ack_order_in_cache(&cache, buy_id, "V-1");

    // Next maintain tick refreshes from cache and trips the guard.
    tester.maintain_orders(best_bid, best_ask);
    assert!(
        tester.modify_rejected_attempted,
        "expected guard to flip once the cache shows venue acceptance",
    );

    // And only once.
    tester.maintain_orders(best_bid, best_ask);
    assert!(tester.modify_rejected_attempted);
}

#[rstest]
#[case::buy(OrderSide::Buy, None, "2999.95", "2999.94")]
#[case::sell(OrderSide::Sell, None, "3001.05", "3001.06")]
#[case::buy_venue_grid(
    OrderSide::Buy,
    Some(SIGNIFICANT_FIGURES_TICK_SCHEME_NAME),
    "2999.90",
    "2999.80"
)]
#[case::sell_venue_grid(
    OrderSide::Sell,
    Some(SIGNIFICANT_FIGURES_TICK_SCHEME_NAME),
    "3001.10",
    "3001.20"
)]
fn test_trigger_limit_order_modify_completes_once_after_acceptance(
    mut config: ExecTesterConfig,
    mut instrument: InstrumentAny,
    #[case] side: OrderSide,
    #[case] tick_scheme: Option<&str>,
    #[case] initial: &str,
    #[case] updated: &str,
) {
    config.enable_limit_buys = side == OrderSide::Buy;
    config.enable_limit_sells = side == OrderSide::Sell;
    config.modify_orders_to_maintain_tob_offset = true;
    config.trigger_limit_order_maintenance_once = true;

    let InstrumentAny::CryptoPerpetual(perpetual) = &mut instrument else {
        panic!("expected a perpetual instrument");
    };

    perpetual.tick_scheme = tick_scheme.map(Ustr::from);
    config.tob_offset_ticks = 5;
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache.clone());
    DataActor::on_start(&mut tester).unwrap();

    let best_bid = Price::from("3000.0");
    let best_ask = Price::from("3001.0");
    tester.maintain_orders(best_bid, best_ask);
    let order_id = tracked_limit_order(&tester, side).client_order_id();
    assert_eq!(
        tracked_limit_order(&tester, side).price(),
        Some(Price::from(initial))
    );
    let expected_price = Price::from(updated);
    assert_eq!(
        limit_order_maintenance_state(&tester, side),
        LimitOrderMaintenanceState::AwaitingAcceptance {
            client_order_id: order_id,
        },
    );

    let risk_saver = capture_risk_commands();
    accept_order(&mut tester, &cache, order_id, "V-ORIGINAL");

    let modifies = modify_orders(&risk_saver);
    assert_eq!(modifies.len(), 1);
    assert_eq!(modifies[0].client_order_id, order_id);
    assert_eq!(modifies[0].price, Some(expected_price));
    assert_eq!(
        cache.borrow().order(&order_id).unwrap().status(),
        OrderStatus::PendingUpdate,
    );
    assert_eq!(
        limit_order_maintenance_state(&tester, side),
        LimitOrderMaintenanceState::AwaitingUpdate {
            client_order_id: order_id,
            price: expected_price,
        },
    );

    tester.on_order_accepted(
        OrderAcceptedSpec::builder()
            .client_order_id(order_id)
            .venue_order_id(VenueOrderId::from("V-ORIGINAL"))
            .build(),
    );
    assert_eq!(modify_orders(&risk_saver).len(), 1);

    update_order(&mut tester, &cache, order_id, expected_price);

    let tracked = tracked_limit_order(&tester, side);
    assert_eq!(tracked.client_order_id(), order_id);
    assert_eq!(tracked.price(), Some(expected_price));
    assert_eq!(tracked.status(), OrderStatus::Accepted);
    assert_eq!(
        limit_order_maintenance_state(&tester, side),
        LimitOrderMaintenanceState::Completed,
    );

    tester.maintain_orders(best_bid, best_ask);
    assert_eq!(modify_orders(&risk_saver).len(), 1);
}

#[rstest]
fn test_trigger_limit_order_modify_ignores_unrelated_acceptance(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
) {
    config.enable_limit_sells = false;
    config.modify_orders_to_maintain_tob_offset = true;
    config.trigger_limit_order_maintenance_once = true;
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache);
    tester.price_offset = Some(tester.get_price_offset(&instrument));
    tester.instrument = Some(instrument);
    tester.maintain_orders(Price::from("3000.0"), Price::from("3001.0"));
    let order_id = tester.buy_order.as_ref().unwrap().client_order_id();
    let risk_saver = capture_risk_commands();

    tester.on_order_accepted(
        OrderAcceptedSpec::builder()
            .client_order_id(ClientOrderId::from("UNRELATED"))
            .build(),
    );

    assert!(modify_orders(&risk_saver).is_empty());
    assert_eq!(
        tester.buy_limit_maintenance_state,
        LimitOrderMaintenanceState::AwaitingAcceptance {
            client_order_id: order_id,
        },
    );
}

#[rstest]
#[case::buy(OrderSide::Buy, None, "2999.95", "2999.94")]
#[case::sell(OrderSide::Sell, None, "3001.05", "3001.06")]
#[case::buy_venue_grid(
    OrderSide::Buy,
    Some(SIGNIFICANT_FIGURES_TICK_SCHEME_NAME),
    "2999.90",
    "2999.80"
)]
#[case::sell_venue_grid(
    OrderSide::Sell,
    Some(SIGNIFICANT_FIGURES_TICK_SCHEME_NAME),
    "3001.10",
    "3001.20"
)]
fn test_trigger_limit_order_cancel_replace_waits_for_cancel_and_completes_once(
    mut config: ExecTesterConfig,
    mut instrument: InstrumentAny,
    #[case] side: OrderSide,
    #[case] tick_scheme: Option<&str>,
    #[case] initial: &str,
    #[case] updated: &str,
) {
    config.enable_limit_buys = side == OrderSide::Buy;
    config.enable_limit_sells = side == OrderSide::Sell;
    config.cancel_replace_orders_to_maintain_tob_offset = true;
    config.trigger_limit_order_maintenance_once = true;

    let InstrumentAny::CryptoPerpetual(perpetual) = &mut instrument else {
        panic!("expected a perpetual instrument");
    };

    perpetual.tick_scheme = tick_scheme.map(Ustr::from);
    config.tob_offset_ticks = 5;
    config.order_qty = Quantity::from("0.010");
    config.order_display_qty = Some(Quantity::from("0.008"));
    let fill_quantity = Quantity::from("0.006");
    let expected_quantity = Quantity::from("0.004");
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache.clone());
    DataActor::on_start(&mut tester).unwrap();

    let best_bid = Price::from("3000.0");
    let best_ask = Price::from("3001.0");
    tester.maintain_orders(best_bid, best_ask);
    let original_id = tracked_limit_order(&tester, side).client_order_id();
    let original_price = Price::from(initial);
    assert_eq!(
        tracked_limit_order(&tester, side).price(),
        Some(original_price)
    );
    let expected_price = Price::from(updated);
    let exec_saver = capture_exec_commands();
    let risk_saver = capture_risk_commands();

    accept_order(&mut tester, &cache, original_id, "V-ORIGINAL");

    assert_eq!(cancel_order_ids(&exec_saver), vec![original_id]);
    assert!(submit_orders(&risk_saver).is_empty());
    assert_eq!(
        tracked_limit_order(&tester, side).client_order_id(),
        original_id
    );
    assert_eq!(
        limit_order_maintenance_state(&tester, side),
        LimitOrderMaintenanceState::AwaitingCancel {
            client_order_id: original_id,
            replacement_price: expected_price,
        },
    );

    tester.maintain_orders(best_bid, best_ask);
    assert!(submit_orders(&risk_saver).is_empty());
    let instrument = tester.instrument.as_ref().unwrap().clone();
    fill_order(
        &mut tester,
        &cache,
        original_id,
        &instrument,
        fill_quantity,
        original_price,
    );
    assert_eq!(
        cache.borrow().order(&original_id).unwrap().leaves_qty(),
        expected_quantity,
    );
    cancel_order(&mut tester, &cache, original_id);

    let replacement_id = tracked_limit_order(&tester, side).client_order_id();
    let submits = submit_orders(&risk_saver);
    assert_ne!(replacement_id, original_id);
    assert_eq!(submits.len(), 1);
    assert_eq!(submits[0].client_order_id, replacement_id);
    assert_eq!(submits[0].order_init.price, Some(expected_price));
    assert_eq!(submits[0].order_init.quantity, expected_quantity);
    assert_eq!(submits[0].order_init.display_qty, Some(expected_quantity));
    assert_eq!(
        limit_order_maintenance_state(&tester, side),
        LimitOrderMaintenanceState::AwaitingReplacementAcceptance {
            client_order_id: replacement_id,
            price: expected_price,
        },
    );

    accept_order(&mut tester, &cache, replacement_id, "V-REPLACEMENT");

    let tracked = tracked_limit_order(&tester, side);
    assert_eq!(tracked.client_order_id(), replacement_id);
    assert_eq!(tracked.price(), Some(expected_price));
    assert_eq!(tracked.status(), OrderStatus::Accepted);
    assert_eq!(
        limit_order_maintenance_state(&tester, side),
        LimitOrderMaintenanceState::Completed,
    );

    tester.maintain_orders(best_bid, best_ask);
    assert_eq!(cancel_order_ids(&exec_saver), vec![original_id]);
    assert_eq!(submit_orders(&risk_saver).len(), 1);
}

#[rstest]
fn test_limit_cancel_replace_arms_bracket_entry(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
) {
    config.enable_limit_buys = true;
    config.enable_limit_sells = false;
    config.enable_brackets = true;
    config.cancel_replace_orders_to_maintain_tob_offset = true;
    config.tob_offset_ticks = 5;
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache.clone());
    tester.price_offset = Some(tester.get_price_offset(&instrument));
    tester.instrument = Some(instrument);

    tester.maintain_orders(Price::from("3000.0"), Price::from("3001.0"));
    let entry_id = tester.buy_order.as_ref().unwrap().client_order_id();
    accept_order(&mut tester, &cache, entry_id, "V-BRACKET");
    let exec_saver = capture_exec_commands();
    let risk_saver = capture_risk_commands();

    tester.maintain_orders(Price::from("3001.0"), Price::from("3002.0"));

    assert_eq!(cancel_order_ids(&exec_saver), vec![entry_id]);
    assert!(submit_orders(&risk_saver).is_empty());
    cancel_order(&mut tester, &cache, entry_id);
    assert_eq!(submit_orders(&risk_saver).len(), 1);
}

#[rstest]
#[case::buy(OrderSide::Buy, ("2999.0", "3000.0"), ("3001.0", "3002.0"), "3000.95")]
#[case::sell(OrderSide::Sell, ("3001.0", "3002.0"), ("2999.0", "3000.0"), "3000.05")]
fn test_limit_drift_toward_market_submits_modify_once(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
    #[case] side: OrderSide,
    #[case] away: (&str, &str),
    #[case] toward: (&str, &str),
    #[case] expected_price: &str,
) {
    config.enable_limit_buys = side == OrderSide::Buy;
    config.enable_limit_sells = side == OrderSide::Sell;
    config.modify_orders_to_maintain_tob_offset = true;
    config.tob_offset_ticks = 5;
    let client_id = config.client_id;
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache.clone());
    tester.price_offset = Some(tester.get_price_offset(&instrument));
    tester.instrument = Some(instrument);
    tester.maintain_orders(Price::from("3000.0"), Price::from("3001.0"));
    let order_id = tracked_limit_order(&tester, side).client_order_id();
    ack_order_in_cache(&cache, order_id, "V-DRIFT");
    let saver = capture_risk_commands();

    tester.maintain_orders(Price::from(away.0), Price::from(away.1));
    assert!(saver.get_messages().is_empty());

    // The second quote finds the order pending update
    for _ in 0..2 {
        tester.maintain_orders(Price::from(toward.0), Price::from(toward.1));
    }

    let modifies = modify_orders(&saver);
    assert_eq!(saver.get_messages().len(), 1);
    assert_eq!(modifies[0].client_order_id, order_id);
    assert_eq!(modifies[0].client_id, client_id);
    assert_eq!(modifies[0].quantity, None);
    assert_eq!(modifies[0].price, Some(Price::from(expected_price)));
    assert_eq!(modifies[0].trigger_price, None);
}

#[rstest]
#[case::buy(OrderSide::Buy, "2999.96")]
#[case::sell(OrderSide::Sell, "3001.04")]
fn test_modify_rejected_moves_price_one_tick_toward_market(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
    #[case] side: OrderSide,
    #[case] expected_price: &str,
) {
    config.enable_limit_buys = side == OrderSide::Buy;
    config.enable_limit_sells = side == OrderSide::Sell;
    config.test_modify_rejected = true;
    config.tob_offset_ticks = 5;
    let client_id = config.client_id;
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache.clone());
    tester.price_offset = Some(tester.get_price_offset(&instrument));
    tester.instrument = Some(instrument);
    let best_bid = Price::from("3000.0");
    let best_ask = Price::from("3001.0");
    tester.maintain_orders(best_bid, best_ask);
    let order_id = tracked_limit_order(&tester, side).client_order_id();
    ack_order_in_cache(&cache, order_id, "V-MODIFY");
    let saver = capture_risk_commands();

    tester.maintain_orders(best_bid, best_ask);

    let modifies = modify_orders(&saver);
    assert_eq!(saver.get_messages().len(), 1);
    assert_eq!(modifies[0].client_order_id, order_id);
    assert_eq!(modifies[0].client_id, client_id);
    assert_eq!(modifies[0].quantity, None);
    assert_eq!(modifies[0].price, Some(Price::from(expected_price)));
    assert_eq!(modifies[0].trigger_price, None);
}

#[rstest]
#[case::both_accepted(&[OrderSide::Sell, OrderSide::Buy], OrderSide::Buy)]
#[case::sell_accepted(&[OrderSide::Sell], OrderSide::Sell)]
fn test_modify_rejected_checks_accepted_buy_before_sell(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
    #[case] accepted_sides: &[OrderSide],
    #[case] expected_side: OrderSide,
) {
    config.test_modify_rejected = true;
    config.tob_offset_ticks = 5;
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache.clone());
    tester.price_offset = Some(tester.get_price_offset(&instrument));
    tester.instrument = Some(instrument);
    let best_bid = Price::from("3000.0");
    let best_ask = Price::from("3001.0");
    tester.maintain_orders(best_bid, best_ask);

    for (i, side) in accepted_sides.iter().enumerate() {
        let order_id = tracked_limit_order(&tester, *side).client_order_id();
        ack_order_in_cache(&cache, order_id, &format!("V-{i}"));
    }

    let expected_id = tracked_limit_order(&tester, expected_side).client_order_id();
    let saver = capture_risk_commands();

    tester.maintain_orders(best_bid, best_ask);

    let modified_ids: Vec<_> = modify_orders(&saver)
        .iter()
        .map(|command| command.client_order_id)
        .collect();
    assert_eq!(modified_ids, vec![expected_id]);
}

#[rstest]
#[case::buy_stop_market(OrderSide::Buy, OrderType::StopMarket, "3003.0", None)]
#[case::sell_stop_market(OrderSide::Sell, OrderType::StopMarket, "3000.0", None)]
#[case::buy_stop_limit(OrderSide::Buy, OrderType::StopLimit, "3003.0", Some("3003.5"))]
#[case::sell_stop_limit(OrderSide::Sell, OrderType::StopLimit, "3000.0", Some("2999.5"))]
#[case::buy_limit_if_touched(OrderSide::Buy, OrderType::LimitIfTouched, "3000.0", Some("3000.5"))]
#[case::sell_limit_if_touched(OrderSide::Sell, OrderType::LimitIfTouched, "3003.0", Some("3002.5"))]
#[case::buy_market_if_touched(OrderSide::Buy, OrderType::MarketIfTouched, "3000.0", None)]
#[case::sell_market_if_touched(OrderSide::Sell, OrderType::MarketIfTouched, "3003.0", None)]
fn test_stop_drift_submits_modify_once(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
    #[case] side: OrderSide,
    #[case] order_type: OrderType,
    #[case] expected_trigger: &str,
    #[case] expected_price: Option<&str>,
) {
    config.enable_limit_buys = false;
    config.enable_limit_sells = false;
    config.enable_stop_buys = side == OrderSide::Buy;
    config.enable_stop_sells = side == OrderSide::Sell;
    config.stop_order_type = order_type;
    config.stop_offset_ticks = 100;
    config.stop_limit_offset_ticks = Some(50);
    config.modify_stop_orders_to_maintain_offset = true;
    let client_id = config.client_id;
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache.clone());
    tester.instrument = Some(instrument);
    tester.maintain_orders(Price::from("3000.0"), Price::from("3001.0"));
    let order_id = tracked_stop_order(&tester, side).client_order_id();
    ack_order_in_cache(&cache, order_id, "V-STOP");
    let saver = capture_risk_commands();

    tester.maintain_orders(Price::from("3000.0"), Price::from("3001.0"));
    assert!(saver.get_messages().is_empty());

    // The second quote finds the order pending update
    for _ in 0..2 {
        tester.maintain_orders(Price::from("3001.0"), Price::from("3002.0"));
    }

    let modifies = modify_orders(&saver);
    assert_eq!(saver.get_messages().len(), 1);
    assert_eq!(modifies[0].client_order_id, order_id);
    assert_eq!(modifies[0].client_id, client_id);
    assert_eq!(modifies[0].quantity, None);
    assert_eq!(modifies[0].price, expected_price.map(Price::from));
    assert_eq!(
        modifies[0].trigger_price,
        Some(Price::from(expected_trigger))
    );
}

// Batch-mode submission must also honor `limit_aggressive`, otherwise IOC/FOK
// fill scenarios silently submit passive prices in batch mode.
#[rstest]
fn test_maintain_batch_limit_pair_limit_aggressive_crosses_spread(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
) {
    config.batch_submit_limit_pair = true;
    config.limit_aggressive = true;
    config.tob_offset_ticks = 5;
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache);
    tester.price_offset = Some(tester.get_price_offset(&instrument));
    tester.instrument = Some(instrument);

    let best_bid = Price::from("3000.0");
    let best_ask = Price::from("3001.0");
    tester.maintain_orders(best_bid, best_ask);

    let buy = tester.buy_order.expect("batch buy should be submitted");
    let sell = tester.sell_order.expect("batch sell should be submitted");
    let buy_price = buy.price().expect("limit order has price");
    let sell_price = sell.price().expect("limit order has price");

    // Aggressive batch: BUY at ask + 5 ticks, SELL at bid - 5 ticks (0.01 increment).
    assert_eq!(buy_price, Price::from("3001.05"));
    assert_eq!(sell_price, Price::from("2999.95"));
    assert!(buy_price >= best_ask, "expected {buy_price} >= {best_ask}");
    assert!(
        sell_price <= best_bid,
        "expected {sell_price} <= {best_bid}"
    );
}

#[rstest]
#[case::below_quantity("0.008", "0.008")]
#[case::above_quantity("0.020", "0.010")]
fn test_maintain_batch_limit_pair_caps_display_qty(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
    #[case] display_qty: &str,
    #[case] expected_display_qty: &str,
) {
    config.batch_submit_limit_pair = true;
    config.order_qty = Quantity::from("0.010");
    config.order_display_qty = Some(Quantity::from(display_qty));
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache);
    tester.price_offset = Some(tester.get_price_offset(&instrument));
    tester.instrument = Some(instrument);
    let saver = capture_risk_commands();

    tester.maintain_orders(Price::from("3000.0"), Price::from("3001.0"));

    let commands = saver.get_messages();

    let [TradingCommand::SubmitOrderList(command)] = commands.as_slice() else {
        panic!("Expected one order list, received {commands:?}");
    };

    let orders: Vec<_> = command
        .order_inits
        .iter()
        .map(|init| (init.order_side, init.quantity, init.display_qty))
        .collect();
    let quantity = Quantity::from("0.010");
    let display_qty = Some(Quantity::from(expected_display_qty));
    assert_eq!(
        orders,
        vec![
            (OrderSide::Buy, quantity, display_qty),
            (OrderSide::Sell, quantity, display_qty),
        ]
    );
}

// BUY StopLimit through the maintain path: trigger above the ask, limit above
// the trigger so `trigger_price <= price` invariant holds.
#[rstest]
fn test_maintain_stop_buy_orders_stop_limit_prices(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
) {
    config.enable_limit_buys = false;
    config.enable_limit_sells = false;
    config.enable_stop_buys = true;
    config.stop_order_type = OrderType::StopLimit;
    config.stop_offset_ticks = 100;
    config.stop_limit_offset_ticks = Some(50);
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache);
    tester.instrument = Some(instrument);

    tester.maintain_orders(Price::from("3000.0"), Price::from("3001.0"));

    let order = tester.buy_stop_order.expect("buy stop order submitted");
    assert_eq!(order.order_type(), OrderType::StopLimit);
    // Trigger: ask + 100 ticks at 0.01 = 3002.0; limit: trigger + 50 ticks = 3002.5.
    assert_eq!(order.trigger_price(), Some(Price::from("3002.0")));
    assert_eq!(order.price(), Some(Price::from("3002.5")));
}

// BUY LimitIfTouched through the maintain path: trigger below the bid, limit
// above the trigger (upstream fix; previously LIT used `trigger - offset`).
#[rstest]
fn test_maintain_stop_buy_orders_lit_prices(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
) {
    config.enable_limit_buys = false;
    config.enable_limit_sells = false;
    config.enable_stop_buys = true;
    config.stop_order_type = OrderType::LimitIfTouched;
    config.stop_offset_ticks = 100;
    config.stop_limit_offset_ticks = Some(50);
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache);
    tester.instrument = Some(instrument);

    tester.maintain_orders(Price::from("3000.0"), Price::from("3001.0"));

    let order = tester.buy_stop_order.expect("buy stop order submitted");
    assert_eq!(order.order_type(), OrderType::LimitIfTouched);
    // Trigger: bid - 100 ticks at 0.01 = 2999.0; limit: trigger + 50 ticks = 2999.5.
    assert_eq!(order.trigger_price(), Some(Price::from("2999.0")));
    assert_eq!(order.price(), Some(Price::from("2999.5")));
}

// SELL StopLimit through the maintain path: trigger below the bid, limit below
// the trigger so `trigger_price >= price` invariant holds.
#[rstest]
fn test_maintain_stop_sell_orders_stop_limit_prices(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
) {
    config.enable_limit_buys = false;
    config.enable_limit_sells = false;
    config.enable_stop_sells = true;
    config.stop_order_type = OrderType::StopLimit;
    config.stop_offset_ticks = 100;
    config.stop_limit_offset_ticks = Some(50);
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache);
    tester.instrument = Some(instrument);

    tester.maintain_orders(Price::from("3000.0"), Price::from("3001.0"));

    let order = tester.sell_stop_order.expect("sell stop order submitted");
    assert_eq!(order.order_type(), OrderType::StopLimit);
    // Trigger: bid - 100 ticks at 0.01 = 2999.0; limit: trigger - 50 ticks = 2998.5.
    assert_eq!(order.trigger_price(), Some(Price::from("2999.0")));
    assert_eq!(order.price(), Some(Price::from("2998.5")));
}

// SELL LimitIfTouched through the maintain path: trigger above the ask, limit
// below the trigger (upstream fix; previously LIT used `trigger + offset`).
#[rstest]
fn test_maintain_stop_sell_orders_lit_prices(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
) {
    config.enable_limit_buys = false;
    config.enable_limit_sells = false;
    config.enable_stop_sells = true;
    config.stop_order_type = OrderType::LimitIfTouched;
    config.stop_offset_ticks = 100;
    config.stop_limit_offset_ticks = Some(50);
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache);
    tester.instrument = Some(instrument);

    tester.maintain_orders(Price::from("3000.0"), Price::from("3001.0"));

    let order = tester.sell_stop_order.expect("sell stop order submitted");
    assert_eq!(order.order_type(), OrderType::LimitIfTouched);
    // Trigger: ask + 100 ticks at 0.01 = 3002.0; limit: trigger - 50 ticks = 3001.5.
    assert_eq!(order.trigger_price(), Some(Price::from("3002.0")));
    assert_eq!(order.price(), Some(Price::from("3001.5")));
}

// BUY bracket: TP above entry, SL below entry, both at `bracket_offset_ticks`.
// The entry order is tracked locally; SL/TP land in the cache via `submit_order_list`.
#[rstest]
fn test_submit_bracket_order_buy_tp_sl_prices(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
) {
    config.enable_brackets = true;
    config.bracket_offset_ticks = 100;
    let instrument_id = instrument.id();
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache.clone());
    tester.instrument = Some(instrument);

    tester
        .submit_bracket_order(OrderSide::Buy, Price::from("3000.0"))
        .expect("bracket submission");

    let cache_ref = cache.borrow();
    let orders = cache_ref.orders(None, Some(&instrument_id), None, None, None);

    let sl = orders
        .iter()
        .find(|o| o.order_side() == OrderSide::Sell && o.order_type() == OrderType::StopMarket)
        .expect("SL stop-market present");
    let tp = orders
        .iter()
        .find(|o| o.order_side() == OrderSide::Sell && o.order_type() == OrderType::Limit)
        .expect("TP limit present");

    // Entry 3000.0 +/- 100 ticks at 0.01 increment: TP = 3001.0, SL trigger = 2999.0.
    assert_eq!(tp.price(), Some(Price::from("3001.0")));
    assert_eq!(tp.trigger_price(), None);
    assert_eq!(tp.contingency_type(), Some(ContingencyType::Ouo));
    assert_eq!(sl.contingency_type(), Some(ContingencyType::Ouo));
    assert_eq!(sl.trigger_price(), Some(Price::from("2999.0")));
}

// SELL bracket: TP below entry, SL above entry. Mirror of the BUY case.
#[rstest]
fn test_submit_bracket_order_sell_tp_sl_prices(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
) {
    config.enable_brackets = true;
    config.bracket_offset_ticks = 100;
    let instrument_id = instrument.id();
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache.clone());
    tester.instrument = Some(instrument);

    tester
        .submit_bracket_order(OrderSide::Sell, Price::from("3000.0"))
        .expect("bracket submission");

    let cache_ref = cache.borrow();
    let orders = cache_ref.orders(None, Some(&instrument_id), None, None, None);

    let sl = orders
        .iter()
        .find(|o| o.order_side() == OrderSide::Buy && o.order_type() == OrderType::StopMarket)
        .expect("SL stop-market present");
    let tp = orders
        .iter()
        .find(|o| o.order_side() == OrderSide::Buy && o.order_type() == OrderType::Limit)
        .expect("TP limit present");

    // Entry 3000.0 +/- 100 ticks at 0.01 increment: TP = 2999.0, SL trigger = 3001.0.
    assert_eq!(tp.price(), Some(Price::from("2999.0")));
    assert_eq!(tp.trigger_price(), None);
    assert_eq!(tp.contingency_type(), Some(ContingencyType::Ouo));
    assert_eq!(sl.contingency_type(), Some(ContingencyType::Ouo));
    assert_eq!(sl.trigger_price(), Some(Price::from("3001.0")));
}

#[rstest]
#[case::buy(OrderSide::Buy, ("3001.0", "3002.0"))]
#[case::sell(OrderSide::Sell, ("2999.0", "3000.0"))]
fn test_stop_cancel_replace_preserves_remaining_qty(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
    #[case] side: OrderSide,
    #[case] next_quote: (&str, &str),
    #[values(OrderType::StopLimit, OrderType::LimitIfTouched)] order_type: OrderType,
    #[values(false, true)] converted_quote_qty: bool,
    #[values(
        ("0.004", "0.006", "0.004"),
        ("0.0044", "0.0056", "0.0036"),
        ("0.0076", "0.0024", "0.0004")
    )]
    partial_fill: (&str, &str, &str),
) {
    config.enable_limit_buys = false;
    config.enable_limit_sells = false;
    config.enable_stop_buys = side == OrderSide::Buy;
    config.enable_stop_sells = side == OrderSide::Sell;
    config.cancel_replace_stop_orders_to_maintain_offset = true;
    config.order_qty = Quantity::from("0.010");
    config.order_display_qty = Some(Quantity::from("0.008"));
    config.use_quote_quantity = converted_quote_qty;
    config.stop_order_type = order_type;
    config.stop_offset_ticks = 5;
    config.stop_limit_offset_ticks = Some(3);
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache.clone());
    tester.instrument = Some(instrument.clone());
    tester.maintain_orders(Price::from("3000.0"), Price::from("3001.0"));
    let original_id = tracked_stop_order(&tester, side).client_order_id();
    ack_order_in_cache(&cache, original_id, "V-PARTIAL");
    if converted_quote_qty {
        let order = cache.borrow().order(&original_id).unwrap().clone();
        let updated = OrderUpdatedSpec::builder()
            .trader_id(order.trader_id())
            .strategy_id(order.strategy_id())
            .instrument_id(order.instrument_id())
            .client_order_id(original_id)
            .quantity(Quantity::from("0.008"))
            .is_quote_quantity(false)
            .build();
        cache
            .borrow_mut()
            .update_order(&OrderEventAny::Updated(updated))
            .unwrap();
    }

    tester.maintain_orders(Price::from(next_quote.0), Price::from(next_quote.1));
    apply_pending_cancel_in_cache(&cache, original_id);
    let price = tracked_stop_order(&tester, side).price().unwrap();
    fill_order(
        &mut tester,
        &cache,
        original_id,
        &instrument,
        Quantity::from(partial_fill.0),
        price,
    );
    let saver = capture_risk_commands();

    cancel_order(&mut tester, &cache, original_id);

    let submits = submit_orders(&saver);

    let expected_qty = Quantity::from(if converted_quote_qty {
        partial_fill.2
    } else {
        partial_fill.1
    });

    assert_eq!(submits.len(), 1);
    assert_eq!(submits[0].order_init.order_type, order_type);
    assert_eq!(submits[0].order_init.order_side, side);
    assert_eq!(submits[0].order_init.quantity, expected_qty);
    assert_eq!(submits[0].order_init.display_qty, Some(expected_qty));
    assert!(!submits[0].order_init.quote_quantity);
    assert_eq!(
        cache.borrow().order(&original_id).unwrap().leaves_qty(),
        expected_qty
    );
}

#[rstest]
#[case::limit("limit")]
#[case::stop("stop")]
#[case::bracket("bracket")]
#[case::batch("batch")]
#[case::market("market")]
fn test_order_submission_preserves_exact_qty_and_params(
    mut config: ExecTesterConfig,
    #[case] mode: &str,
    #[values(OrderSide::Buy, OrderSide::Sell)] side: OrderSide,
) {
    let quantity = if cfg!(feature = "high-precision") {
        Quantity::from("1.0000000000000001")
    } else {
        Quantity::from("12345678.123456789")
    };

    let mut binary = binary_option();
    binary.size_precision = quantity.precision;
    binary.size_increment = Quantity::from_raw(1, quantity.precision);
    let instrument = InstrumentAny::BinaryOption(binary);
    let instrument_id = instrument.id();
    let params = Params::new([("td_mode".to_string(), "isolated".into())].into());
    config.instrument_id = instrument_id;
    config.order_qty = quantity;
    config.order_params = Some(params.clone());
    config.enable_stop_buys = true;
    config.enable_stop_sells = true;
    config.batch_submit_limit_pair = mode == "batch";
    config.bracket_offset_ticks = 1;
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache.clone());
    tester.price_offset = Some(1);
    tester.instrument = Some(instrument);
    let saver = capture_risk_commands();

    match mode {
        "limit" => tester
            .submit_limit_order(side, Price::from("0.50"))
            .unwrap(),
        "stop" => tester
            .submit_stop_order(side, Price::from("0.50"), None)
            .unwrap(),
        "bracket" => tester
            .submit_bracket_order(side, Price::from("0.50"))
            .unwrap(),
        "batch" => tester.maintain_orders(Price::from("0.49"), Price::from("0.51")),
        "market" => {
            let signed_qty = if side == OrderSide::Buy {
                quantity.as_decimal()
            } else {
                -quantity.as_decimal()
            };

            tester.open_position(signed_qty).unwrap();
        }
        _ => unreachable!(),
    }

    let commands = saver.get_messages();
    let cache = cache.borrow();
    let orders = cache.orders(None, Some(&instrument_id), None, None, None);

    let expected_count = match mode {
        "bracket" => 3,
        "batch" => 2,
        _ => 1,
    };

    assert_eq!(commands.len(), 1);

    match &commands[0] {
        TradingCommand::SubmitOrder(command) => assert_eq!(command.params, Some(params)),
        TradingCommand::SubmitOrderList(command) => assert_eq!(command.params, Some(params)),
        command => panic!("Unexpected command {command:?}"),
    }

    assert_eq!(orders.len(), expected_count);

    for order in orders {
        assert_eq!(order.quantity(), quantity);
    }
}

#[rstest]
#[case::cached("cached")]
#[case::waiting("waiting")]
#[case::received("received")]
fn test_on_stop_releases_owned_subscriptions(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
    #[case] instrument_state: &str,
    #[values(false, true)] dry_run: bool,
    #[values(false, true)] can_unsubscribe: bool,
) {
    config.dry_run = dry_run;
    config.can_unsubscribe = can_unsubscribe;
    config.cancel_orders_on_stop = false;
    config.close_positions_on_stop = false;
    config.subscribe_book = true;
    let instrument_id = instrument.id();
    let cache = if instrument_state == "cached" {
        create_cache_with_instrument(&instrument)
    } else {
        Rc::new(RefCell::new(Cache::default()))
    };

    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache);
    let (handler, saver) = get_typed_into_message_saving_handler::<DataCommand>(None);
    msgbus::register_data_command_endpoint(
        MessagingSwitchboard::data_engine_queue_execute(),
        handler,
    );
    DataActor::on_start(&mut tester).unwrap();
    if instrument_state == "received" {
        tester.on_instrument(&instrument).unwrap();
    }

    tester.on_stop().unwrap();

    let releases: Vec<_> = saver
        .get_messages()
        .into_iter()
        .filter_map(|command| match command {
            DataCommand::Unsubscribe(command) => Some(command),
            _ => None,
        })
        .collect();

    let kinds: Vec<_> = releases
        .iter()
        .map(|command| match command {
            UnsubscribeCommand::Instrument(_) => "instrument",
            UnsubscribeCommand::Quotes(_) => "quotes",
            UnsubscribeCommand::Trades(_) => "trades",
            UnsubscribeCommand::BookSnapshots(_) => "book",
            command => panic!("Unexpected release {command:?}"),
        })
        .collect();

    let expected = if can_unsubscribe {
        match instrument_state {
            "cached" => vec!["quotes", "trades", "book"],
            "waiting" => vec!["instrument", "quotes", "trades"],
            "received" => vec!["instrument", "quotes", "trades", "book"],
            _ => unreachable!(),
        }
    } else {
        vec![]
    };

    assert_eq!(kinds, expected);

    for command in releases {
        assert_eq!(command.instrument_ids(), Some([instrument_id].as_slice()));
    }
}

fn capture_risk_commands() -> TypedIntoMessageSavingHandler<TradingCommand> {
    let (handler, saver): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
        get_typed_into_message_saving_handler(None);
    msgbus::register_trading_command_endpoint(
        MessagingSwitchboard::risk_engine_queue_execute(),
        handler,
    );
    saver
}

fn capture_exec_commands() -> TypedIntoMessageSavingHandler<TradingCommand> {
    let (handler, saver): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
        get_typed_into_message_saving_handler(None);
    msgbus::register_trading_command_endpoint(
        MessagingSwitchboard::exec_engine_queue_execute(),
        handler,
    );
    saver
}

fn capture_exec_cancels() -> TypedIntoMessageSavingHandler<TradingCommand> {
    capture_exec_commands()
}

fn modify_orders(saver: &TypedIntoMessageSavingHandler<TradingCommand>) -> Vec<ModifyOrder> {
    saver
        .get_messages()
        .into_iter()
        .filter_map(|cmd| match cmd {
            TradingCommand::ModifyOrder(cmd) => Some(cmd),
            _ => None,
        })
        .collect()
}

fn submit_orders(saver: &TypedIntoMessageSavingHandler<TradingCommand>) -> Vec<SubmitOrder> {
    saver
        .get_messages()
        .into_iter()
        .filter_map(|cmd| match cmd {
            TradingCommand::SubmitOrder(cmd) => Some(cmd),
            _ => None,
        })
        .collect()
}

fn cancel_order_ids(saver: &TypedIntoMessageSavingHandler<TradingCommand>) -> Vec<ClientOrderId> {
    saver
        .get_messages()
        .into_iter()
        .filter_map(|cmd| match cmd {
            TradingCommand::CancelOrder(cmd) => Some(cmd.client_order_id),
            _ => None,
        })
        .collect()
}

fn tracked_limit_order(tester: &ExecTester, side: OrderSide) -> &OrderAny {
    match side {
        OrderSide::Buy => tester.buy_order.as_ref().expect("buy order should exist"),
        OrderSide::Sell => tester.sell_order.as_ref().expect("sell order should exist"),
    }
}

fn tracked_stop_order(tester: &ExecTester, side: OrderSide) -> &OrderAny {
    match side {
        OrderSide::Buy => tester
            .buy_stop_order
            .as_ref()
            .expect("buy stop order should exist"),
        OrderSide::Sell => tester
            .sell_stop_order
            .as_ref()
            .expect("sell stop order should exist"),
    }
}

fn limit_order_maintenance_state(
    tester: &ExecTester,
    side: OrderSide,
) -> LimitOrderMaintenanceState {
    match side {
        OrderSide::Buy => tester.buy_limit_maintenance_state,
        OrderSide::Sell => tester.sell_limit_maintenance_state,
    }
}

fn stop_cancel_replace_attempted(tester: &ExecTester, side: OrderSide) -> bool {
    match side {
        OrderSide::Buy => tester.buy_stop_cancel_replace_attempted,
        OrderSide::Sell => tester.sell_stop_cancel_replace_attempted,
    }
}

fn rejected_event_for(order: &OrderAny) -> OrderRejected {
    OrderRejectedSpec::builder()
        .trader_id(order.trader_id())
        .strategy_id(order.strategy_id())
        .instrument_id(order.instrument_id())
        .client_order_id(order.client_order_id())
        .account_id(AccountId::from("SIM-001"))
        .event_id(UUID4::new())
        .build()
}

// Bracket TP/SL legs stay INITIALIZED until the entry fills; on_stop must reach
// them via cache.order_lists() since no live index covers them.
#[rstest]
#[case::initialized(false, false, false)]
#[case::resting_default(true, false, false)]
#[case::resting_individual(true, true, false)]
#[case::resting_batch(true, false, true)]
fn test_on_stop_cancels_bracket_legs_once(
    #[case] resting: bool,
    #[case] individual: bool,
    #[case] batch: bool,
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
) {
    config.use_individual_cancels_on_stop = individual;
    config.use_batch_cancel_on_stop = batch;
    config.enable_brackets = true;
    config.bracket_offset_ticks = 100;
    config.close_positions_on_stop = false;
    config.can_unsubscribe = false;
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache.clone());
    tester.instrument = Some(instrument);

    tester
        .submit_bracket_order(OrderSide::Buy, Price::from("3000.0"))
        .unwrap();

    let entry = tester.buy_order.as_ref().expect("entry must exist").clone();
    let order_list_id = entry.order_list_id().expect("bracket order list id");
    let order_list = {
        let cache_ref = cache.borrow();
        cache_ref.order_list(&order_list_id).cloned()
    }
    .expect("order list cached");

    let parent_id = entry.client_order_id();
    if resting {
        ack_order_in_cache(&cache, parent_id, "V-ENTRY");
    }

    let saver = capture_exec_cancels();

    tester.on_stop().unwrap();

    let mut targets = cancel_order_ids(&saver);
    let commands = saver.get_messages();
    let mut venue_wide = 0;

    for command in &commands {
        if let TradingCommand::CancelAllOrders(cancel) = command {
            venue_wide += 1;
            let cache = cache.borrow();
            targets.extend(
                cache
                    .orders_open(
                        Some(&entry.instrument_id().venue),
                        Some(&cancel.instrument_id),
                        None,
                        None,
                        cancel.order_side,
                    )
                    .into_iter()
                    .map(|order| order.client_order_id()),
            );
        }
    }

    let mut expected = order_list.client_order_ids;
    targets.sort();
    expected.sort();
    assert_eq!(targets, expected);
    assert_eq!(venue_wide, usize::from(!individual && !batch));
    assert_eq!(commands.len(), cancel_order_ids(&saver).len() + venue_wide);
}

// PENDING_CANCEL sits in both open and inflight indexes; the candidate sweep
// must skip it and return each order exactly once.
#[rstest]
fn test_collect_cancellable_orders_dedupes_and_skips_pending_cancel(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
) {
    config.enable_limit_buys = true;
    config.enable_limit_sells = true;
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache.clone());
    tester.price_offset = Some(tester.get_price_offset(&instrument));
    tester.instrument = Some(instrument);

    tester.maintain_orders(Price::from("3000.0"), Price::from("3001.0"));

    let buy_id = tester.buy_order.as_ref().unwrap().client_order_id();
    let sell_id = tester.sell_order.as_ref().unwrap().client_order_id();

    ack_order_in_cache(&cache, buy_id, "V-OPEN");
    ack_order_in_cache(&cache, sell_id, "V-PENDING");
    apply_pending_cancel_in_cache(&cache, sell_id);

    let strategy_id = StrategyId::new(tester.actor_id().inner());
    let candidates = tester.collect_cancellable_orders(tester.config.instrument_id, strategy_id);
    let candidate_ids: Vec<ClientOrderId> = candidates.iter().map(Order::client_order_id).collect();

    assert!(candidate_ids.contains(&buy_id));
    assert!(!candidate_ids.contains(&sell_id));
    let unique: AHashSet<ClientOrderId> = candidate_ids.iter().copied().collect();
    assert_eq!(unique.len(), candidate_ids.len());
}

fn ack_order_in_cache(
    cache: &Rc<RefCell<Cache>>,
    cid: ClientOrderId,
    venue_order_id: &str,
) -> OrderAccepted {
    let order = cache
        .borrow()
        .order(&cid)
        .map(|o| o.cloned())
        .expect("order present");
    let accepted = OrderAcceptedSpec::builder()
        .trader_id(order.trader_id())
        .strategy_id(order.strategy_id())
        .instrument_id(order.instrument_id())
        .client_order_id(cid)
        .venue_order_id(VenueOrderId::from(venue_order_id))
        .build();
    cache
        .borrow_mut()
        .update_order(&OrderEventAny::Accepted(accepted))
        .unwrap();
    accepted
}

fn accept_order(
    tester: &mut ExecTester,
    cache: &Rc<RefCell<Cache>>,
    client_order_id: ClientOrderId,
    venue_order_id: &str,
) {
    let accepted = ack_order_in_cache(cache, client_order_id, venue_order_id);
    tester.on_order_accepted(accepted);
}

fn cancel_order(
    tester: &mut ExecTester,
    cache: &Rc<RefCell<Cache>>,
    client_order_id: ClientOrderId,
) {
    let order = cache
        .borrow()
        .order(&client_order_id)
        .map(|order| order.clone())
        .expect("order present");
    let canceled = OrderCanceledSpec::builder()
        .trader_id(order.trader_id())
        .strategy_id(order.strategy_id())
        .instrument_id(order.instrument_id())
        .client_order_id(client_order_id)
        .maybe_venue_order_id(order.venue_order_id())
        .maybe_account_id(order.account_id())
        .build();
    cache
        .borrow_mut()
        .update_order(&OrderEventAny::Canceled(canceled))
        .unwrap();
    tester.on_order_canceled(&canceled);
}

fn fill_order(
    tester: &mut ExecTester,
    cache: &Rc<RefCell<Cache>>,
    client_order_id: ClientOrderId,
    instrument: &InstrumentAny,
    quantity: Quantity,
    price: Price,
) {
    let order = cache
        .borrow()
        .order(&client_order_id)
        .map(|order| order.clone())
        .expect("order present");
    let filled = OrderFilledTestBuilder::new(&order, instrument)
        .last_qty(quantity)
        .last_px(price)
        .without_position_id()
        .without_commission()
        .build();
    cache.borrow_mut().update_order(&filled).unwrap();
    let OrderEventAny::Filled(filled) = filled else {
        unreachable!()
    };
    tester.on_order_filled(&filled);
}

fn update_order(
    tester: &mut ExecTester,
    cache: &Rc<RefCell<Cache>>,
    client_order_id: ClientOrderId,
    price: Price,
) {
    let order = cache
        .borrow()
        .order(&client_order_id)
        .map(|order| order.clone())
        .expect("order present");
    let updated = OrderUpdatedSpec::builder()
        .trader_id(order.trader_id())
        .strategy_id(order.strategy_id())
        .instrument_id(order.instrument_id())
        .client_order_id(client_order_id)
        .quantity(order.quantity())
        .maybe_venue_order_id(order.venue_order_id())
        .maybe_account_id(order.account_id())
        .price(price)
        .build();
    cache
        .borrow_mut()
        .update_order(&OrderEventAny::Updated(updated))
        .unwrap();
    tester.on_order_updated(updated);
}

fn apply_rejected_in_cache(cache: &Rc<RefCell<Cache>>, cid: ClientOrderId) {
    let order = cache
        .borrow()
        .order(&cid)
        .map(|o| o.cloned())
        .expect("order present");
    cache
        .borrow_mut()
        .update_order(&OrderEventAny::Rejected(rejected_event_for(&order)))
        .unwrap();
}

#[rstest]
#[case::bid_only(false)]
#[case::ask_only(true)]
fn test_quote_prices_only_the_available_side(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
    #[case] has_ask: bool,
) {
    config.tob_offset_ticks = 1;
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache);
    tester.price_offset = Some(tester.get_price_offset(&instrument));
    tester.instrument = Some(instrument.clone());
    let saver = capture_risk_commands();

    let (bid_price, ask_price, bid_size, ask_size, side, expected) = if has_ask {
        ("0.00", "3001.00", "0", "1", OrderSide::Sell, "3001.01")
    } else {
        ("3000.00", "0.00", "1", "0", OrderSide::Buy, "2999.99")
    };

    let quote = QuoteTick::new(
        instrument.id(),
        Price::from(bid_price),
        Price::from(ask_price),
        Quantity::from(bid_size),
        Quantity::from(ask_size),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    tester.on_quote(&quote).unwrap();

    let commands = saver.get_messages();

    let [TradingCommand::SubmitOrder(order)] = commands.as_slice() else {
        panic!("expected one order, received {commands:?}");
    };

    assert_eq!(order.order_init.order_side, side);
    assert_eq!(order.order_init.price, Some(Price::from(expected)));
}

// Clamp on: a BUY offset larger than the bid pulls up to min_price instead of
// underflowing to the adapter signer.
#[rstest]
fn test_maintain_buy_orders_clamps_price_to_instrument_min(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
) {
    config.enable_limit_buys = true;
    config.enable_limit_sells = false;
    config.tob_offset_ticks = 10_000_000; // Drives the buy price below min_price
    config.clamp_to_instrument_price_range = true;
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache);
    tester.price_offset = Some(tester.get_price_offset(&instrument));
    tester.instrument = Some(instrument.clone());

    tester.maintain_orders(Price::from("0.50"), Price::from("0.51"));

    let buy = tester.buy_order.as_ref().expect("buy order submitted");
    assert_eq!(buy.price(), instrument.min_price());
}

#[rstest]
fn test_maintain_buy_orders_without_clamp_skips_non_positive_price(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
) {
    config.enable_limit_buys = true;
    config.enable_limit_sells = false;
    config.tob_offset_ticks = 10_000_000;
    config.clamp_to_instrument_price_range = false;
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache.clone());
    tester.price_offset = Some(tester.get_price_offset(&instrument));
    tester.instrument = Some(instrument);
    let saver = capture_risk_commands();

    tester.maintain_orders(Price::from("0.50"), Price::from("0.51"));

    assert!(saver.get_messages().is_empty());
    assert!(
        cache
            .borrow()
            .orders(None, None, None, None, None)
            .is_empty()
    );
}

#[rstest]
#[case::buy(false, false)]
#[case::sell(true, false)]
#[case::batch_buy(false, true)]
#[case::batch_sell(true, true)]
fn test_limit_offset_without_price_bounds(
    mut config: ExecTesterConfig,
    instrument_unbounded: InstrumentAny,
    #[case] aggressive: bool,
    #[case] batch: bool,
    #[values(5, 664, 665, 5000)] ticks: u64,
    #[values(false, true)] clamp: bool,
    #[values(false, true)] is_option: bool,
) {
    let instrument = if is_option {
        InstrumentAny::CryptoOption(crypto_option_btc_deribit(
            4,
            3,
            Price::from("0.0001"),
            Quantity::from("0.001"),
        ))
    } else {
        instrument_unbounded
    };

    config.instrument_id = instrument.id();
    config.client_id = Some(ClientId::new(instrument.id().venue.as_str()));
    config.order_qty = Quantity::from("1.000");
    config.enable_limit_buys = batch || !aggressive;
    config.enable_limit_sells = batch || aggressive;
    config.limit_aggressive = aggressive;
    config.batch_submit_limit_pair = batch;
    config.tob_offset_ticks = ticks;
    config.clamp_to_instrument_price_range = clamp;
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache.clone());
    tester.price_offset = Some(ticks);
    tester.instrument = Some(instrument);
    let saver = capture_risk_commands();

    let quote = QuoteTick::new(
        tester.config.instrument_id,
        Price::from("0.0665"),
        Price::from("0.0670"),
        Quantity::from("2.000"),
        Quantity::from("3.000"),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    tester.on_quote(&quote).unwrap();

    let commands = saver.get_messages();
    let cache = cache.borrow();
    let orders = cache.orders(None, None, None, None, None);
    let instrument = cache.instrument(&tester.config.instrument_id).unwrap();

    assert_eq!(instrument.min_price(), None);
    assert_eq!(instrument.max_price(), None);
    assert_eq!(instrument.allows_negative_price(), is_option);

    if ticks >= 665 {
        assert!(commands.is_empty());
        assert!(orders.is_empty());
        return;
    }

    assert_eq!(commands.len(), 1);

    let inits = match &commands[0] {
        TradingCommand::SubmitOrder(command) => {
            assert!(!batch);
            vec![&command.order_init]
        }
        TradingCommand::SubmitOrderList(command) => {
            assert!(batch);
            command.order_inits.iter().collect()
        }
        command => panic!("Unexpected command {command:?}"),
    };

    let expected_sides = match (batch, aggressive) {
        (true, _) => vec![OrderSide::Buy, OrderSide::Sell],
        (false, true) => vec![OrderSide::Sell],
        (false, false) => vec![OrderSide::Buy],
    };

    let sides: Vec<_> = inits.iter().map(|init| init.order_side).collect();

    assert_eq!(sides, expected_sides);
    assert_eq!(orders.len(), inits.len());

    let (bid_target, ask_target) = if ticks == 664 {
        (Price::from("0.0001"), Price::from("0.1334"))
    } else {
        (Price::from("0.0660"), Price::from("0.0675"))
    };

    for init in inits {
        let expected_price = match (init.order_side, aggressive) {
            (OrderSide::Buy, false) | (OrderSide::Sell, true) => bid_target,
            (OrderSide::Buy, true) | (OrderSide::Sell, false) => ask_target,
        };

        assert_eq!(init.price, Some(expected_price));
        assert_eq!(init.quantity, Quantity::from("1.000"));
        assert_eq!(init.order_type, OrderType::Limit);
    }
}

#[rstest]
#[case::buy_active(OrderSide::Buy)]
#[case::sell_active(OrderSide::Sell)]
fn test_batch_limit_pair_waits_until_both_sides_need_orders(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
    #[case] active: OrderSide,
) {
    config.batch_submit_limit_pair = true;
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache.clone());
    tester.price_offset = Some(tester.get_price_offset(&instrument));
    tester.instrument = Some(instrument);
    let best_bid = Price::from("3000.0");
    let best_ask = Price::from("3001.0");
    tester.maintain_orders(best_bid, best_ask);
    let active_id = tracked_limit_order(&tester, active).client_order_id();
    let rejected_id = tracked_limit_order(&tester, active.opposite()).client_order_id();
    ack_order_in_cache(&cache, active_id, "V-ACTIVE");
    apply_rejected_in_cache(&cache, rejected_id);
    let saver = capture_risk_commands();

    tester.maintain_orders(best_bid, best_ask);

    assert!(saver.get_messages().is_empty());
}

#[rstest]
fn test_batch_limit_pair_recovers_after_non_positive_price(
    mut config: ExecTesterConfig,
    instrument_unbounded: InstrumentAny,
    #[values(false, true)] aggressive: bool,
    #[values(665, 5000)] ticks: u64,
) {
    config.batch_submit_limit_pair = true;
    config.enable_limit_buys = true;
    config.enable_limit_sells = true;
    config.limit_aggressive = aggressive;
    config.tob_offset_ticks = ticks;
    let cache = create_cache_with_instrument(&instrument_unbounded);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache.clone());
    tester.price_offset = Some(ticks);
    tester.instrument = Some(instrument_unbounded);
    let saver = capture_risk_commands();
    let mut quote = quote_for(tester.config.instrument_id);
    quote.bid_price = Price::from("0.0665");
    quote.ask_price = Price::from("0.0670");

    tester.on_quote(&quote).unwrap();

    assert!(saver.get_messages().is_empty());
    assert!(
        cache
            .borrow()
            .orders(None, None, None, None, None)
            .is_empty()
    );

    tester
        .on_quote(&quote_for(tester.config.instrument_id))
        .unwrap();

    let commands = saver.get_messages();

    let [TradingCommand::SubmitOrderList(command)] = commands.as_slice() else {
        panic!("Expected one order list, received {commands:?}");
    };

    assert_eq!(command.order_inits.len(), 2);
    assert_eq!(command.order_inits[0].order_side, OrderSide::Buy);
    assert_eq!(command.order_inits[1].order_side, OrderSide::Sell);
    assert_eq!(cache.borrow().orders(None, None, None, None, None).len(), 2);
}

#[rstest]
fn test_maintain_buy_orders_without_clamp_preserves_positive_price_below_minimum(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
) {
    config.enable_limit_buys = true;
    config.enable_limit_sells = false;
    config.tob_offset_ticks = 5;
    config.clamp_to_instrument_price_range = false;
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache.clone());
    tester.price_offset = Some(5);
    tester.instrument = Some(instrument);
    let saver = capture_risk_commands();
    let mut quote = quote_for(tester.config.instrument_id);
    quote.bid_price = Price::from("0.50");
    quote.ask_price = Price::from("0.51");

    tester.on_quote(&quote).unwrap();

    let commands = saver.get_messages();

    let [TradingCommand::SubmitOrder(command)] = commands.as_slice() else {
        panic!("Expected one order, received {commands:?}");
    };

    let cache = cache.borrow();
    let instrument = cache.instrument(&tester.config.instrument_id).unwrap();

    assert_eq!(instrument.min_price(), Some(Price::from("1.0")));
    assert_eq!(command.order_init.price, Some(Price::from("0.45")));
    assert_eq!(command.order_init.order_side, OrderSide::Buy);
    assert_eq!(command.order_init.quantity, Quantity::from("0.001"));
    assert_eq!(command.order_init.order_type, OrderType::Limit);
    assert_eq!(cache.orders(None, None, None, None, None).len(), 1);
}

#[rstest]
fn test_bracket_offset_skips_non_positive_entry_price(
    mut config: ExecTesterConfig,
    instrument_unbounded: InstrumentAny,
    #[values(OrderSide::Buy, OrderSide::Sell)] side: OrderSide,
    #[values(665, 5000)] ticks: u64,
) {
    config.enable_limit_buys = side == OrderSide::Buy;
    config.enable_limit_sells = side == OrderSide::Sell;
    config.limit_aggressive = side == OrderSide::Sell;
    config.enable_brackets = true;
    config.tob_offset_ticks = ticks;
    let cache = create_cache_with_instrument(&instrument_unbounded);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache.clone());
    tester.price_offset = Some(ticks);
    tester.instrument = Some(instrument_unbounded);
    let saver = capture_risk_commands();

    tester.maintain_orders(Price::from("0.0665"), Price::from("0.0670"));

    assert!(saver.get_messages().is_empty());
    assert!(
        cache
            .borrow()
            .orders(None, None, None, None, None)
            .is_empty()
    );
}

// Clamp must reach the bracket SL leg, not only the entry price passed in by
// the caller.
#[rstest]
fn test_submit_bracket_order_clamps_sl_trigger_to_instrument_min(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
) {
    config.enable_brackets = true;
    config.bracket_offset_ticks = 10_000_000;
    config.clamp_to_instrument_price_range = true;
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache.clone());
    tester.instrument = Some(instrument.clone());

    tester
        .submit_bracket_order(OrderSide::Buy, Price::from("0.50"))
        .unwrap();

    let entry = tester.buy_order.as_ref().expect("entry submitted");
    let order_list_id = entry.order_list_id().expect("bracket order list id");
    let order_list = {
        let cache_ref = cache.borrow();
        cache_ref.order_list(&order_list_id).cloned()
    }
    .expect("order list cached");

    let cache_ref = cache.borrow();
    let sl = order_list
        .client_order_ids
        .iter()
        .filter_map(|cid| cache_ref.order(cid).map(|o| o.cloned()))
        .find(|o| o.order_type() == OrderType::StopMarket)
        .expect("SL leg present");
    assert_eq!(sl.trigger_price(), instrument.min_price());
}

// An INITIALIZED non-bracket order lives only in `orders_active_local`; the
// default cancel-all branch must still reach it.
#[rstest]
fn test_on_stop_cancels_initialized_non_bracket_via_default_branch(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
) {
    config.enable_limit_buys = true;
    config.enable_limit_sells = false;
    config.use_individual_cancels_on_stop = false;
    config.use_batch_cancel_on_stop = false;
    config.close_positions_on_stop = false;
    config.can_unsubscribe = false;
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache);
    tester.price_offset = Some(tester.get_price_offset(&instrument));
    tester.instrument = Some(instrument);

    tester.maintain_orders(Price::from("3000.0"), Price::from("3001.0"));
    let buy_id = tester
        .buy_order
        .as_ref()
        .expect("buy order created")
        .client_order_id();

    let saver = capture_exec_cancels();

    tester.on_stop().unwrap();

    let canceled = cancel_order_ids(&saver);
    assert!(
        canceled.contains(&buy_id),
        "expected CancelOrder for INITIALIZED non-bracket order, saw {canceled:?}",
    );
}

fn apply_pending_cancel_in_cache(cache: &Rc<RefCell<Cache>>, cid: ClientOrderId) {
    let order = cache
        .borrow()
        .order(&cid)
        .map(|o| o.cloned())
        .expect("order present");
    let event = OrderPendingCancelSpec::builder()
        .trader_id(order.trader_id())
        .strategy_id(order.strategy_id())
        .instrument_id(order.instrument_id())
        .client_order_id(cid)
        .account_id(order.account_id().expect("account id"))
        .maybe_venue_order_id(order.venue_order_id())
        .build();
    cache
        .borrow_mut()
        .update_order(&OrderEventAny::PendingCancel(event))
        .unwrap();
}

// Bracket sweep must not hijack a `batch_submit_limit_pair` OrderList, otherwise
// the configured batch mode is starved.
#[rstest]
fn test_batch_submit_limit_pair_flows_through_batch_cancel(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
) {
    config.batch_submit_limit_pair = true;
    config.use_batch_cancel_on_stop = true;
    config.close_positions_on_stop = false;
    config.can_unsubscribe = false;
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache.clone());
    tester.price_offset = Some(tester.get_price_offset(&instrument));
    tester.instrument = Some(instrument);

    tester.maintain_orders(Price::from("3000.0"), Price::from("3001.0"));

    let buy_id = tester.buy_order.as_ref().unwrap().client_order_id();
    let sell_id = tester.sell_order.as_ref().unwrap().client_order_id();
    // ACCEPTED so they are eligible for batch (active-local is filtered out).
    ack_order_in_cache(&cache, buy_id, "V-BATCH-BUY");
    ack_order_in_cache(&cache, sell_id, "V-BATCH-SELL");

    let saver = capture_exec_cancels();

    tester.on_stop().unwrap();

    let messages = saver.get_messages();
    let batch_count = messages
        .iter()
        .filter(|c| matches!(c, TradingCommand::CancelOrders(_)))
        .count();
    let cancel_count = messages
        .iter()
        .filter(|c| matches!(c, TradingCommand::CancelOrder(_)))
        .count();
    assert_eq!(batch_count, 1, "expected exactly one BatchCancelOrders");
    assert_eq!(
        cancel_count, 0,
        "expected no per-order CancelOrders, saw {messages:?}",
    );
}

// The venue has no record of an INITIALIZED order, so batch mode must cancel it locally
#[rstest]
fn test_on_stop_batch_mode_cancels_initialized_order_individually(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
) {
    config.batch_submit_limit_pair = true;
    config.use_batch_cancel_on_stop = true;
    config.close_positions_on_stop = false;
    config.can_unsubscribe = false;
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache.clone());
    tester.price_offset = Some(tester.get_price_offset(&instrument));
    tester.instrument = Some(instrument);
    tester.maintain_orders(Price::from("3000.0"), Price::from("3001.0"));
    let buy_id = tester.buy_order.as_ref().unwrap().client_order_id();
    let sell_id = tester.sell_order.as_ref().unwrap().client_order_id();
    ack_order_in_cache(&cache, buy_id, "V-BATCH-BUY");
    let saver = capture_exec_cancels();

    tester.on_stop().unwrap();

    let commands = saver.get_messages();

    let [
        TradingCommand::CancelOrder(local),
        TradingCommand::CancelOrders(batch),
    ] = commands.as_slice()
    else {
        panic!("Expected one local cancel then one batch, received {commands:?}");
    };

    let batched: Vec<_> = batch
        .cancels
        .iter()
        .map(|cancel| cancel.client_order_id)
        .collect();
    assert_eq!(local.client_order_id, sell_id);
    assert_eq!(batched, vec![buy_id]);
}

// Individual cancel mode must also reach INITIALIZED orders via
// `orders_active_local` in `collect_cancellable_orders`.
#[rstest]
fn test_on_stop_individual_mode_cancels_initialized_order(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
) {
    config.enable_limit_buys = true;
    config.enable_limit_sells = false;
    config.use_individual_cancels_on_stop = true;
    config.use_batch_cancel_on_stop = false;
    config.close_positions_on_stop = false;
    config.can_unsubscribe = false;
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache);
    tester.price_offset = Some(tester.get_price_offset(&instrument));
    tester.instrument = Some(instrument);

    tester.maintain_orders(Price::from("3000.0"), Price::from("3001.0"));
    let buy_id = tester.buy_order.as_ref().unwrap().client_order_id();

    let saver = capture_exec_cancels();

    tester.on_stop().unwrap();

    let canceled = cancel_order_ids(&saver);
    assert!(
        canceled.contains(&buy_id),
        "individual mode must cancel INITIALIZED non-bracket order, saw {canceled:?}",
    );
}

// Bracket legs must be excluded from `collect_cancellable_orders` so the bracket
// sweep + configured branch don't double-cancel them.
#[rstest]
fn test_collect_cancellable_orders_excludes_contingency_group(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
) {
    config.enable_brackets = true;
    config.enable_limit_buys = true;
    config.enable_limit_sells = false;
    config.bracket_offset_ticks = 100;
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache.clone());
    tester.instrument = Some(instrument.clone());

    tester
        .submit_bracket_order(OrderSide::Buy, Price::from("3000.0"))
        .unwrap();
    let entry_id = tester.buy_order.as_ref().unwrap().client_order_id();
    let order_list_id = tester
        .buy_order
        .as_ref()
        .unwrap()
        .order_list_id()
        .expect("bracket order_list_id");

    // Plain limit added directly so it lands in cache without an OrderList.
    let plain = tester
        .order()
        .limit()
        .instrument_id(instrument.id())
        .order_side(OrderSide::Sell)
        .quantity(Quantity::from("0.01"))
        .price(Price::from("3500.0"))
        .call();
    let plain_id = plain.client_order_id();
    cache
        .borrow_mut()
        .add_order(plain, None, None, true)
        .unwrap();

    let strategy_id = StrategyId::new(tester.actor_id().inner());
    let candidates = tester.collect_cancellable_orders(tester.config.instrument_id, strategy_id);
    let candidate_ids: Vec<ClientOrderId> = candidates.iter().map(Order::client_order_id).collect();

    assert!(
        candidate_ids.contains(&plain_id),
        "plain limit must be in candidates, saw {candidate_ids:?}",
    );
    assert!(
        !candidate_ids.contains(&entry_id),
        "bracket entry must NOT be in candidates (handled by bracket sweep)",
    );
    let bracket_ids: AHashSet<ClientOrderId> = cache
        .borrow()
        .order_list(&order_list_id)
        .unwrap()
        .client_order_ids
        .iter()
        .copied()
        .collect();

    for id in &candidate_ids {
        assert!(
            !bracket_ids.contains(id),
            "candidate {id} is a bracket leg; should have been excluded",
        );
    }
}

// SELL overflow mirror: a huge offset above the ask must clamp down to max_price.
#[rstest]
fn test_maintain_sell_orders_clamps_price_to_instrument_max(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
) {
    config.enable_limit_buys = false;
    config.enable_limit_sells = true;
    config.tob_offset_ticks = 10_000_000; // Drives the sell price above max_price
    config.clamp_to_instrument_price_range = true;
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache);
    tester.price_offset = Some(tester.get_price_offset(&instrument));
    tester.instrument = Some(instrument.clone());

    tester.maintain_orders(Price::from("100.0"), Price::from("101.0"));

    let sell = tester.sell_order.as_ref().expect("sell order submitted");
    assert_eq!(sell.price(), instrument.max_price());
}

// BUY stop trigger overflow: clamp down to max_price.
#[rstest]
fn test_maintain_stop_buy_orders_clamps_trigger_to_instrument_max(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
) {
    config.enable_limit_buys = false;
    config.enable_limit_sells = false;
    config.enable_stop_buys = true;
    config.stop_order_type = OrderType::StopMarket;
    config.stop_offset_ticks = 10_000_000;
    config.clamp_to_instrument_price_range = true;
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache);
    tester.instrument = Some(instrument.clone());

    tester.maintain_orders(Price::from("100.0"), Price::from("101.0"));

    let stop = tester.buy_stop_order.as_ref().expect("buy stop submitted");
    assert_eq!(stop.trigger_price(), instrument.max_price());
}

// SELL stop trigger underflow: clamp up to min_price.
#[rstest]
fn test_maintain_stop_sell_orders_clamps_trigger_to_instrument_min(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
) {
    config.enable_limit_buys = false;
    config.enable_limit_sells = false;
    config.enable_stop_sells = true;
    config.stop_order_type = OrderType::StopMarket;
    config.stop_offset_ticks = 10_000_000;
    config.clamp_to_instrument_price_range = true;
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache);
    tester.instrument = Some(instrument.clone());

    tester.maintain_orders(Price::from("5.0"), Price::from("6.0"));

    let stop = tester
        .sell_stop_order
        .as_ref()
        .expect("sell stop submitted");
    assert_eq!(stop.trigger_price(), instrument.min_price());
}

// Clamp is a no-op for a positive price when both bounds are None
#[rstest]
fn test_clamp_passes_through_when_instrument_unbounded(mut config: ExecTesterConfig) {
    let mut perp = crypto_perpetual_ethusdt();
    perp.min_price = None;
    perp.max_price = None;
    let instrument = InstrumentAny::CryptoPerpetual(perp);

    config.enable_limit_buys = true;
    config.enable_limit_sells = false;
    config.tob_offset_ticks = 5;
    config.clamp_to_instrument_price_range = true;
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache);
    tester.price_offset = Some(tester.get_price_offset(&instrument));
    tester.instrument = Some(instrument);

    tester.maintain_orders(Price::from("0.50"), Price::from("0.51"));

    let buy = tester.buy_order.as_ref().expect("buy submitted");
    assert_eq!(buy.price(), Some(Price::from("0.45")));
}

#[rstest]
fn test_on_start_rejects_bypassed_zero_book_interval_ms(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
) {
    // A config that reaches the actor without going through `build()`/`validate()`
    // (serde or a struct-literal mutation) can carry a zero, which the subscribe
    // path must reject rather than treat as a default depth/interval.
    config.instrument_id = instrument.id();
    config.subscribe_book = true;
    config.book_interval_ms = 0;
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache);

    let result = DataActor::on_start(&mut tester);
    assert!(result.is_err());
    assert!(result.unwrap_err().to_string().contains("book_interval_ms"));
}

#[rstest]
fn test_on_start_rejects_bypassed_zero_book_depth(
    mut config: ExecTesterConfig,
    instrument: InstrumentAny,
) {
    config.instrument_id = instrument.id();
    config.subscribe_book = true;
    config.book_depth = Some(0);
    let cache = create_cache_with_instrument(&instrument);
    let mut tester = ExecTester::new(config);
    register_exec_tester(&mut tester, cache);

    let result = DataActor::on_start(&mut tester);
    assert!(result.is_err());
    assert!(result.unwrap_err().to_string().contains("book_depth"));
}
