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

use std::{cell::RefCell, rc::Rc};

use nautilus_backtest::{config::SimulatedVenueConfig, exchange::SimulatedExchange};
#[cfg(feature = "defi")]
use nautilus_common::{cache::Cache, clock::VirtualClock};
use nautilus_common::{
    messages::execution::{CancelOrder, ModifyOrder, SubmitOrder, SubmitOrderList, TradingCommand},
    msgbus::{self, MessagingSwitchboard, stubs::get_typed_into_message_saving_handler},
};
use nautilus_core::{DurationNanos, UUID4, UnixNanos};
use nautilus_execution::models::{
    fee::{FeeModelAny, MakerTakerFeeModel},
    latency::{LatencyModelHandle, StaticLatencyModel},
};
#[cfg(feature = "defi")]
use nautilus_execution::order_manager::{OrderManagerAction, manager::OrderManager};
use nautilus_model::{
    data::QuoteTick,
    enums::{
        AccountType, BookType, ContingencyType, LiquiditySide, OmsType, OrderSide, OrderStatus,
        OrderType,
    },
    events::{OrderEventAny, OrderEventType, order::spec::OrderPendingUpdateSpec},
    fees::MakerTakerFeeRates,
    identifiers::{
        AccountId, ClientOrderId, InstrumentId, OrderListId, PositionId, StrategyId, Symbol,
        TraderId, Venue, VenueOrderId,
    },
    instruments::{CryptoPerpetual, Instrument, InstrumentAny, stubs::crypto_perpetual_ethusdt},
    orders::{Order, OrderAny, OrderList, OrderTestBuilder, stubs::TestOrderEventStubs},
    position::Position,
    stubs::TestDefault,
    types::{Currency, Money, Price, Quantity},
};
#[cfg(feature = "defi")]
use nautilus_model::{
    identifiers::TradeId, instruments::stubs::currency_pair_btcusdt,
    orders::stubs::OrderFilledTestBuilder,
};
use rstest::rstest;
use rust_decimal::Decimal;

use super::{capture_order_events, get_exchange, get_exchange_with_config};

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
