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

use nautilus_model::events::OrderCanceled;

use super::*;

#[rstest]
fn test_on_start_cancels_emulated_child_of_closed_positionless_parent(instrument: CryptoPerpetual) {
    let (_clock, cache, emulator) = create_emulator();
    add_instrument_to_cache(&cache, &instrument);

    let mut parent = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(ClientOrderId::from("O-PARENT"))
        .side(OrderSide::Buy)
        .price(Price::from("5000.00"))
        .quantity(Quantity::from(1))
        .submit(true)
        .build();
    parent
        .apply(OrderEventAny::Canceled(OrderCanceled::new(
            parent.trader_id(),
            parent.strategy_id(),
            parent.instrument_id(),
            parent.client_order_id(),
            UUID4::new(),
            0.into(),
            0.into(),
            false,
            None,
            None,
            None,
            None,
        )))
        .unwrap();
    assert!(parent.is_closed());
    assert!(parent.position_id().is_none());

    let mut child = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument.id())
        .client_order_id(ClientOrderId::from("O-CHILD"))
        .side(OrderSide::Sell)
        .trigger_price(Price::from("4900.00"))
        .quantity(Quantity::from(1))
        .emulation_trigger(TriggerType::BidAsk)
        .parent_order_id(parent.client_order_id())
        .build();
    child
        .apply(OrderEventAny::Emulated(OrderEmulated::new(
            child.trader_id(),
            child.strategy_id(),
            child.instrument_id(),
            child.client_order_id(),
            UUID4::new(),
            0.into(),
            0.into(),
            None,
        )))
        .unwrap();
    assert_eq!(child.status(), OrderStatus::Emulated);

    cache
        .borrow_mut()
        .add_order(parent.clone(), None, None, false)
        .unwrap();
    cache
        .borrow_mut()
        .add_order(child.clone(), None, None, false)
        .unwrap();

    emulator.borrow_mut().on_start().unwrap();

    assert_eq!(
        cache
            .borrow()
            .order(&child.client_order_id())
            .unwrap()
            .status(),
        OrderStatus::Canceled
    );
}

#[rstest]
#[case::targeted_parent(StartupPurge::ParentOrder, true, OrderStatus::Canceled)]
#[case::bulk_parent(StartupPurge::ClosedOrders, true, OrderStatus::Canceled)]
#[case::position(StartupPurge::Position, true, OrderStatus::Canceled)]
#[case::orphan_open_position(StartupPurge::ParentOrder, false, OrderStatus::Canceled)]
#[case::parent_and_closed_position(StartupPurge::None, true, OrderStatus::Canceled)]
#[case::parent_and_open_position(StartupPurge::None, false, OrderStatus::Emulated)]
fn test_on_start_recovers_oto_child_after_purge(
    instrument: CryptoPerpetual,
    #[case] purge: StartupPurge,
    #[case] close_position: bool,
    #[case] expected_status: OrderStatus,
) {
    let (_clock, cache, emulator) = create_emulator();
    let instrument = InstrumentAny::CryptoPerpetual(instrument);
    let position_id = PositionId::from("P-OTO");
    let (parent_id, child_id) =
        cache_emulated_oto_pair(&mut cache.borrow_mut(), &instrument, position_id, |_| {});
    let parent_fill = cache
        .borrow()
        .order_ref(&parent_id)
        .unwrap()
        .last_event()
        .clone();
    let mut position = Position::new(&instrument, parent_fill.into());
    cache
        .borrow_mut()
        .add_position(&position, OmsType::Hedging)
        .unwrap();

    if close_position {
        let closing_order = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument.id())
            .client_order_id(ClientOrderId::from("O-CLOSE"))
            .side(OrderSide::Sell)
            .quantity(Quantity::from(1))
            .build();
        let fill = OrderFilledTestBuilder::new(&closing_order, &instrument)
            .trade_id(TradeId::from("T-CLOSE"))
            .position_id(position_id)
            .last_px(Price::from("5001.00"))
            .build();
        position.apply(&fill.into());
        cache.borrow_mut().update_position(&position).unwrap();
        assert!(cache.borrow().is_position_closed(&position_id));
    }

    match purge {
        StartupPurge::None => {}
        StartupPurge::ParentOrder => cache.borrow_mut().purge_order(parent_id, false).unwrap(),
        StartupPurge::ClosedOrders => cache
            .borrow_mut()
            .purge_closed_orders(UnixNanos::from(u64::MAX), 0, false)
            .unwrap(),
        StartupPurge::Position => cache
            .borrow_mut()
            .purge_position(position_id, false)
            .unwrap(),
    }

    {
        let cache = cache.borrow();
        assert_eq!(
            cache.order_exists(&parent_id),
            matches!(purge, StartupPurge::None | StartupPurge::Position)
        );
        assert_eq!(
            cache.position_exists(&position_id),
            !matches!(purge, StartupPurge::Position)
        );
    }

    emulator.borrow_mut().on_start().unwrap();

    assert_emulated_oto_recovery(
        &cache,
        &emulator,
        instrument.id(),
        child_id,
        expected_status,
    );
}

#[rstest]
fn test_on_start_reactivates_emulated_oto_child_of_spread() {
    let (_clock, cache, emulator) = create_emulator();
    let instrument = InstrumentAny::FuturesSpread(futures_spread_es());
    let position_id = PositionId::from("P-OTO");
    let (parent_id, child_id) =
        cache_emulated_oto_pair(&mut cache.borrow_mut(), &instrument, position_id, |_| {});
    assert_eq!(
        cache.borrow().order_ref(&parent_id).unwrap().position_id(),
        Some(position_id)
    );
    assert!(!cache.borrow().position_exists(&position_id));

    emulator.borrow_mut().on_start().unwrap();

    assert_emulated_oto_recovery(
        &cache,
        &emulator,
        instrument.id(),
        child_id,
        OrderStatus::Emulated,
    );
}

enum StartupPurge {
    None,
    ParentOrder,
    ClosedOrders,
    Position,
}
