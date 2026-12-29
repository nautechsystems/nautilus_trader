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

use nautilus_common::{cache::Cache, clock::VirtualClock};
use nautilus_core::UnixNanos;
use nautilus_model::{
    data::{OrderBookDelta, order::BookOrder},
    enums::{
        AccountType, BookAction, BookType, OmsType, OrderSide, OrderStatus, OrderType, RecordFlag,
    },
    events::{OrderEventAny, OrderFilled},
    identifiers::{ClientOrderId, PositionId, TradeId},
    instruments::{Instrument, InstrumentAny, stubs::crypto_perpetual_ethusdt},
    orderbook::OrderBook,
    orders::{Order, OrderAny, OrderTestBuilder, stubs::TestOrderEventStubs},
    types::{Money, Price, Quantity},
};

use super::{
    FeeModelAny, FillModel, FillModelHandle, MakerTakerFeeModel, OrderMatchingEngine,
    OrderMatchingEngineConfig,
};

pub(crate) fn pending_position_fill(
    instrument: &InstrumentAny,
    position_id: PositionId,
    id: &str,
    side: OrderSide,
    quantity: &str,
) -> (OrderAny, OrderFilled) {
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .client_order_id(ClientOrderId::from(id))
        .side(side)
        .quantity(Quantity::from(quantity))
        .submit(true)
        .build();

    let OrderEventAny::Filled(fill) = TestOrderEventStubs::filled(
        &order,
        instrument,
        Some(TradeId::from(id)),
        Some(position_id),
        Some(Price::from("1000.00")),
        None,
        None,
        Some(Money::zero(instrument.quote_currency())),
        None,
        None,
    ) else {
        unreachable!()
    };

    (order, fill)
}

pub(crate) fn build_book_engine(
    cache: Rc<RefCell<Cache>>,
    book_type: BookType,
    liquidity_consumption: bool,
    use_market_order_acks: bool,
) -> (OrderMatchingEngine, Rc<RefCell<Vec<OrderEventAny>>>) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());

    let mut engine = OrderMatchingEngine::new(
        instrument,
        1,
        FillModelHandle::default(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
        book_type,
        OmsType::Netting,
        AccountType::Margin,
        Rc::new(RefCell::new(VirtualClock::new())),
        cache.clone(),
        OrderMatchingEngineConfig {
            liquidity_consumption,
            use_market_order_acks,
            ..Default::default()
        },
    );

    for (side, price) in [(OrderSide::Buy, "1499.00"), (OrderSide::Sell, "1501.00")] {
        engine
            .process_order_book_delta(&OrderBookDelta::new(
                engine.instrument.id(),
                BookAction::Add,
                BookOrder::new(side, Price::from(price), Quantity::from("10.000"), 0),
                RecordFlag::F_LAST as u8,
                1,
                UnixNanos::from(1),
                UnixNanos::from(1),
            ))
            .unwrap();
    }

    let events = Rc::new(RefCell::new(Vec::new()));
    let saved_events = events.clone();
    engine.set_event_handler(Rc::new(move |event| {
        if matches!(&event, OrderEventAny::Triggered(_)) {
            assert_eq!(
                cache
                    .borrow()
                    .order(&event.client_order_id())
                    .unwrap()
                    .status(),
                OrderStatus::Triggered
            );
        } else {
            cache.borrow_mut().update_order(&event).unwrap();
        }

        saved_events.borrow_mut().push(event);
    }));

    (engine, events)
}

pub(crate) struct TestBookFillModel {
    pub(crate) book: OrderBook,
}

impl FillModel for TestBookFillModel {
    fn is_limit_filled(&mut self) -> anyhow::Result<bool> {
        Ok(true)
    }

    fn is_slipped(&mut self) -> anyhow::Result<bool> {
        Ok(false)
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

pub(crate) fn get_queue_engine(
    instrument: InstrumentAny,
    book_type: BookType,
) -> (OrderMatchingEngine, Rc<RefCell<Cache>>) {
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));

    let config = OrderMatchingEngineConfig {
        trade_execution: true,
        queue_position: true,
        ..Default::default()
    };

    let mut engine = OrderMatchingEngine::new(
        instrument,
        1,
        FillModelHandle::default(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
        book_type,
        OmsType::Netting,
        AccountType::Margin,
        clock,
        Rc::clone(&cache),
        config,
    );

    let handler_cache = Rc::clone(&cache);
    engine.set_event_handler(Rc::new(move |event: OrderEventAny| {
        if let Ok(mut cache) = handler_cache.try_borrow_mut() {
            let _ = cache.update_order(&event);
        }
    }));

    (engine, cache)
}
