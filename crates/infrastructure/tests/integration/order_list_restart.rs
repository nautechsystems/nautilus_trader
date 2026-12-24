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

use nautilus_common::{
    cache::{
        Cache, CacheConfig,
        database::{CacheDatabaseAdapter, CacheDatabaseFactory},
    },
    clock::VirtualClock,
    factories::OrderFactory,
};
use nautilus_core::{UUID4, UnixNanos};
use nautilus_execution::engine::ExecutionEngine;
use nautilus_model::{
    enums::OrderSide,
    identifiers::{ClientOrderId, InstrumentId, OrderListId, StrategyId, TraderId},
    instruments::{Instrument, InstrumentAny, stubs::crypto_perpetual_ethusdt},
    orders::{Order, OrderAny, OrderList},
    types::{Price, Quantity},
};

const TS_NOW: UnixNanos = UnixNanos::new(1_800_000_000_000_000_000);

pub(super) async fn check_order_lists_restored_with_unused_ids(
    adapter: Box<dyn CacheDatabaseAdapter>,
    database: &impl CacheDatabaseFactory,
    config: CacheConfig,
    trader_id: TraderId,
) -> Box<dyn CacheDatabaseAdapter> {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let instrument_id = instrument.id();
    let strategy_id = StrategyId::from("LISTS-001");
    let mut cache = Cache::default();
    cache.set_database(adapter);
    cache
        .add_currency(instrument.base_currency().unwrap())
        .unwrap();
    cache.add_currency(instrument.quote_currency()).unwrap();
    cache.add_instrument(instrument).unwrap();

    let mut factory = order_factory(trader_id, strategy_id);
    let bracket = factory
        .bracket()
        .instrument_id(instrument_id)
        .order_side(OrderSide::Buy)
        .quantity(Quantity::from("1.000"))
        .tp_price(Price::from("5500.00"))
        .sl_trigger_price(Price::from("4500.00"))
        .call();

    // The bracket orders already carry the first list ID
    let bracket_list = OrderList::from_orders(&bracket, TS_NOW);
    let standalone = market_order(&mut factory, instrument_id);
    let mut batch = [(); 8].map(|()| market_order(&mut factory, instrument_id));
    let batch_list = factory.create_list(&mut batch, UnixNanos::new(TS_NOW.as_u64() + 1));

    for order in bracket.iter().chain([&standalone]).chain(&batch) {
        cache.add_order(order.clone(), None, None, false).unwrap();
    }

    cache.add_order_list(bracket_list.clone()).unwrap();
    cache.add_order_list(batch_list.clone()).unwrap();
    cache.dispose();

    let adapter = database
        .create(trader_id, UUID4::new(), config.clone())
        .await
        .unwrap();
    let cache = Rc::new(RefCell::new(Cache::new(None, Some(adapter))));
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let mut engine = ExecutionEngine::new(clock, Rc::clone(&cache), None);
    for _ in 0..2 {
        engine.load_cache().await.unwrap();
        let cache = cache.borrow();
        assert_eq!(
            cache.orders_total_count(None, None, Some(&strategy_id), None, None),
            12
        );
        assert_eq!(
            cache
                .order_lists(None, None, Some(&strategy_id), None)
                .len(),
            2
        );
        assert_restored(&cache, &bracket_list);
        assert_restored(&cache, &batch_list);
        assert_eq!(
            cache
                .order(&standalone.client_order_id())
                .unwrap()
                .order_list_id(),
            None
        );
    }

    let mut factory = order_factory(trader_id, strategy_id);
    factory.restore_id_counts(&cache.borrow());
    let mut order = [market_order(&mut factory, instrument_id)];
    let new_order_id = order[0].client_order_id();
    let new_list = factory.create_list(&mut order, TS_NOW);
    let id_exists = cache.borrow().order_exists(&new_order_id);
    let list_id_exists = cache.borrow().order_list_exists(&new_list.id);
    let [order] = order;
    cache
        .borrow_mut()
        .add_order(order, None, None, false)
        .unwrap();
    cache.borrow_mut().add_order_list(new_list.clone()).unwrap();

    let tags = format!("20270115-080000-{}-001", trader_id.get_tag());
    assert!(!id_exists);
    assert!(!list_id_exists);
    assert_eq!(new_order_id, ClientOrderId::from(format!("O-{tags}-13")));
    assert_eq!(
        new_list.id,
        OrderListId::from(format!("OL-{tags}-3").as_str())
    );

    for order_list in [&bracket_list, &batch_list, &new_list] {
        assert_restored(&cache.borrow(), order_list);
    }

    cache.borrow_mut().dispose();
    database
        .create(trader_id, UUID4::new(), config)
        .await
        .unwrap()
}

fn assert_restored(cache: &Cache, expected: &OrderList) {
    let order_list = cache.order_list(&expected.id).unwrap();
    assert_eq!(order_list.instrument_id, expected.instrument_id);
    assert_eq!(order_list.strategy_id, expected.strategy_id);
    assert_eq!(order_list.client_order_ids, expected.client_order_ids);

    // The list's own `ts_init` is not persisted, so the orders' `ts_init` stands in for it
    assert_eq!(order_list.ts_init, TS_NOW);
}

fn order_factory(trader_id: TraderId, strategy_id: StrategyId) -> OrderFactory {
    let clock = VirtualClock::new();
    clock.set_time(TS_NOW);

    OrderFactory::new(
        trader_id,
        strategy_id,
        None,
        None,
        Rc::new(RefCell::new(clock)),
        false,
        true,
    )
}

fn market_order(factory: &mut OrderFactory, instrument_id: InstrumentId) -> OrderAny {
    factory.market(
        instrument_id,
        OrderSide::Buy,
        Quantity::from("1.000"),
        None,
        None,
        None,
        None,
        None,
        None,
        None,
    )
}
