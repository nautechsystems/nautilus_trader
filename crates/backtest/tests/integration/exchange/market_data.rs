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

use nautilus_backtest::{config::SimulatedVenueConfig, exchange::SimulatedExchange};
use nautilus_common::{
    cache::Cache,
    clock::VirtualClock,
    messages::execution::{SubmitOrder, SubmitOrderList, TradingCommand},
    msgbus,
};
use nautilus_core::{UUID4, UnixNanos};
use nautilus_execution::models::fee::{FeeModelAny, MakerTakerFeeModel};
use nautilus_model::{
    data::{
        Bar, BarType, BookOrder, InstrumentClose, InstrumentStatus, OrderBookDelta,
        OrderBookDeltas, QuoteTick, TradeTick,
    },
    enums::{
        AccountType, AggressorSide, AssetClass, BookAction, BookType, InstrumentCloseType,
        LiquiditySide, MarketStatus, MarketStatusAction, OmsType, OptionKind, OptionPremiumStyle,
        OrderSide, OrderType, SettlementType,
    },
    events::{OrderEventAny, OrderFilled},
    identifiers::{
        AccountId, ClientOrderId, InstrumentId, OrderListId, StrategyId, Symbol, TradeId, TraderId,
        Venue,
    },
    instruments::{
        CryptoOption, CryptoPerpetual, Instrument, InstrumentAny, OptionContract,
        stubs::{crypto_perpetual_ethusdt, futures_contract_es, option_contract_appl},
    },
    orders::{Order, OrderAny, OrderList, OrderTestBuilder, stubs::TestOrderEventStubs},
    stubs::TestDefault,
    types::{Currency, Money, Price, Quantity},
};
use rstest::rstest;
use ustr::Ustr;

use super::{
    add_fx_position, get_exchange, get_exchange_with_config, get_exchange_with_oms,
    register_order_event_saving_handler,
};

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
#[case::cash_account(
    AccountType::Cash,
    Currency::USD(),
    Currency::USD(),
    "Futures-style option TEST.SIM requires a margin account"
)]
#[case::different_currency(
    AccountType::Margin,
    Currency::EUR(),
    Currency::EUR(),
    "An explicit conversion is required to clear futures-style option TEST.SIM in EUR"
)]
#[case::unseeded_currency(
    AccountType::Margin,
    Currency::USD(),
    Currency::EUR(),
    "Futures-style option TEST.SIM requires an account balance in USD"
)]
fn test_futures_style_option_rejects_incompatible_terms(
    #[case] account_type: AccountType,
    #[case] settlement_currency: Currency,
    #[case] account_currency: Currency,
    #[case] expected: &str,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let config = SimulatedVenueConfig::builder()
        .venue(Venue::new("SIM"))
        .oms_type(OmsType::Netting)
        .account_type(account_type)
        .book_type(BookType::L2_MBP)
        .starting_balances(vec![Money::zero(account_currency)])
        .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
        .build()
        .unwrap();
    let mut exchange = SimulatedExchange::new(config, cache, clock).unwrap();
    let mut option = option_contract_appl();
    option.id = InstrumentId::from("TEST.SIM");
    option.premium_style = Some(OptionPremiumStyle::FuturesStyle);
    option.settlement_currency = settlement_currency;

    let error = exchange.add_instrument(option.into_any()).unwrap_err();
    assert_eq!(error.to_string(), expected);
    assert_eq!(exchange.instrument_ids().count(), 0);
}

fn futures_option_exchange(
    scheduled_expiry: UnixNanos,
    defer: bool,
) -> (
    Rc<RefCell<SimulatedExchange>>,
    InstrumentId,
    InstrumentId,
    Price,
) {
    let mut future = futures_contract_es(Some(0.into()), Some(2_000.into()));
    future.id = InstrumentId::from("FUTURE.SIM");
    let mut option = option_contract_appl();
    option.id = InstrumentId::from("CALL.SIM");
    option.activation_ns = 0.into();
    option.expiration_ns = scheduled_expiry;
    option.asset_class = future.asset_class;
    option.underlying = future.underlying;
    option.underlying_instrument_id = Some(future.id);
    option.settlement_type = Some(SettlementType::Physical);
    option.multiplier = future.multiplier;
    let strike = option.strike_price;
    let future_id = future.id;
    let option_id = option.id;
    let config = SimulatedVenueConfig::builder()
        .venue(future_id.venue)
        .futures_settlement_option_ids([option_id].into())
        .defer_option_settlement(defer)
        .oms_type(OmsType::Netting)
        .account_type(AccountType::Margin)
        .book_type(BookType::L1_MBP)
        .starting_balances(vec![Money::from("1_000_000 USD")])
        .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
        .build()
        .unwrap();
    let exchange = get_exchange_with_config(config);
    let future = future.into_any();
    let option = option.into_any();
    let cache = exchange.borrow().cache().clone();
    cache.borrow_mut().add_instrument(future.clone()).unwrap();
    add_fx_position(&mut cache.borrow_mut(), &option, "OPT", "1", "5.00");
    exchange.borrow_mut().add_instrument(future).unwrap();
    exchange.borrow_mut().add_instrument(option).unwrap();
    (exchange, option_id, future_id, strike)
}

#[rstest]
#[case::settlement_first(&[InstrumentCloseType::Settlement, InstrumentCloseType::ContractExpired])]
#[case::expiry_first(&[InstrumentCloseType::ContractExpired, InstrumentCloseType::Settlement])]
#[case::deliverable(&[InstrumentCloseType::Settlement])]
fn test_direct_exchange_futures_option_exercise(
    #[case] closes: &[InstrumentCloseType],
    #[values(0, 10)] delay: u64,
    #[values(false, true)] early: bool,
    #[values(false, true)] defer: bool,
) {
    let expiry = UnixNanos::from(1_000);
    let received = UnixNanos::from(expiry.as_u64() + delay);
    let scheduled = if early { 1_500.into() } else { expiry };
    let (exchange, option_id, future_id, strike) = futures_option_exchange(scheduled, defer);
    let mut exchange = exchange.borrow_mut();
    let events = register_order_event_saving_handler();

    if early {
        exchange
            .process_instrument_close(InstrumentClose::new(
                option_id,
                Price::from("0.00"),
                InstrumentCloseType::ContractExpired,
                expiry,
                expiry,
            ))
            .unwrap();
    }

    if received > expiry {
        exchange.process_instrument_expirations(expiry);
        assert!(events.get_messages().is_empty());
    }

    for &kind in closes {
        let (price, ts_event) = if kind == InstrumentCloseType::Settlement {
            (Price::from("160.00"), expiry)
        } else {
            (Price::from("0.00"), received)
        };
        let close = InstrumentClose::new(future_id, price, kind, ts_event, received);
        exchange.process_instrument_close(close).unwrap();
    }

    let fills = || {
        events
            .get_messages()
            .into_iter()
            .filter_map(|event| match event {
                OrderEventAny::Filled(fill) => Some((
                    fill.instrument_id,
                    fill.last_qty,
                    fill.last_px,
                    fill.ts_event,
                )),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(fills(), vec![], "Exercise before end of timestamp");
    exchange.process_instrument_expirations(received);
    exchange.process_instrument_expirations(received);

    if closes.contains(&InstrumentCloseType::ContractExpired) {
        assert!(events.get_messages().is_empty());
    } else {
        assert_eq!(
            fills(),
            vec![
                (option_id, Quantity::from(1), Price::from("0.00"), received),
                (future_id, Quantity::from(1), strike, received)
            ]
        );
    }
}
