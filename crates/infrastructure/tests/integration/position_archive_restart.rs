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

use bytes::Bytes;
use nautilus_common::{
    cache::{
        Cache, CacheConfig, CacheSnapshotRef,
        database::{CacheDatabaseAdapter, CacheDatabaseFactory},
    },
    clock::{Clock, VirtualClock},
};
use nautilus_core::{UUID4, UnixNanos};
use nautilus_execution::engine::ExecutionEngine;
use nautilus_model::{
    accounts::MarginAccount,
    enums::{AccountType, LiquiditySide, OmsType, OrderSide, OrderType},
    events::AccountState,
    identifiers::{
        AccountId, ClientOrderId, PositionId, StrategyId, TradeId, TraderId, VenueOrderId,
    },
    instruments::{Instrument, InstrumentAny, stubs::crypto_perpetual_ethusdt},
    orders::{Order, builder::OrderTestBuilder, stubs::TestOrderEventStubs},
    types::{AccountBalance, Money, Price, Quantity},
};
use nautilus_portfolio::portfolio::Portfolio;
use rust_decimal::Decimal;

const BUY: OrderSide = OrderSide::Buy;
const SELL: OrderSide = OrderSide::Sell;

struct Session {
    orders: usize,
    signed_qty: Decimal,
    realized_pnl: Option<Money>,
    blobs: Vec<Bytes>,
}

pub(super) async fn check_archived_cycles_survive_restarts(
    adapter: Box<dyn CacheDatabaseAdapter>,
    database: &impl CacheDatabaseFactory,
    config: CacheConfig,
    trader_id: TraderId,
) -> Box<dyn CacheDatabaseAdapter> {
    let first = run_session(adapter, trader_id, &[BUY, SELL, BUY, SELL, BUY]).await;
    let adapter = connect(database, &config, trader_id).await;
    let idle = run_session(adapter, trader_id, &[]).await;
    let adapter = connect(database, &config, trader_id).await;
    let resumed = run_session(adapter, trader_id, &[SELL, BUY]).await;
    let adapter = connect(database, &config, trader_id).await;
    let last = run_session(adapter, trader_id, &[]).await;
    let adapter = connect(database, &config, trader_id).await;
    let closed = run_session(adapter, trader_id, &[SELL]).await;
    let adapter = connect(database, &config, trader_id).await;
    archive_without_reopening(adapter).await;
    let adapter = connect(database, &config, trader_id).await;
    let reopened = run_session(adapter, trader_id, &[BUY]).await;

    for (session, orders, signed_qty, realized_pnl) in [
        (&first, 5, Decimal::ONE, "-0.50 USDT"),
        (&idle, 5, Decimal::ONE, "-0.50 USDT"),
        (&resumed, 7, Decimal::ONE, "-0.70 USDT"),
        (&last, 7, Decimal::ONE, "-0.70 USDT"),
        (&closed, 8, Decimal::ZERO, "-0.80 USDT"),
        (&reopened, 9, Decimal::ONE, "-0.90 USDT"),
    ] {
        assert_eq!(session.orders, orders);
        assert_eq!(session.signed_qty, signed_qty);
        assert_eq!(session.realized_pnl, Some(Money::from(realized_pnl)));
    }

    assert_eq!(first.blobs.len(), 2);
    assert_eq!(idle.blobs, first.blobs);
    assert_eq!(resumed.blobs.len(), 3);
    assert_eq!(resumed.blobs[..2], first.blobs);
    assert_eq!(last.blobs, resumed.blobs);
    assert_eq!(closed.blobs, resumed.blobs);
    assert_eq!(reopened.blobs.len(), 4);
    assert_eq!(reopened.blobs[..3], resumed.blobs);

    connect(database, &config, trader_id).await
}

async fn connect(
    database: &impl CacheDatabaseFactory,
    config: &CacheConfig,
    trader_id: TraderId,
) -> Box<dyn CacheDatabaseAdapter> {
    database
        .create(trader_id, UUID4::new(), config.clone())
        .await
        .unwrap()
}

// Leaves the backing as a stop between archiving a closed cycle and storing the next one does
async fn archive_without_reopening(adapter: Box<dyn CacheDatabaseAdapter>) {
    let mut cache = Cache::new(None, Some(adapter));
    cache.reload().await.unwrap();
    cache.build_index();
    let position_ids = cache.position_ids(None, None, None, None);
    let position_id = position_ids.into_iter().next().unwrap();
    let position = cache.position_owned(&position_id).unwrap();
    cache.snapshot_position(&position).unwrap();

    assert_eq!(cache.position_snapshot_count(&position_id), 4);
    cache.dispose();
}

// Loads the cache, fills one unit at 100 for each of the `sides`, then stops
async fn run_session(
    adapter: Box<dyn CacheDatabaseAdapter>,
    trader_id: TraderId,
    sides: &[OrderSide],
) -> Session {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let instrument_id = instrument.id();
    let strategy_id = StrategyId::from("ARCHIVE-001");
    let position_id = PositionId::from(format!("{instrument_id}-{strategy_id}"));
    let account_id = AccountId::from("SIM-001");
    let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::new(None, Some(adapter))));
    let mut portfolio = Portfolio::new(Rc::clone(&clock), Rc::clone(&cache), None);
    let mut engine = ExecutionEngine::new(clock, Rc::clone(&cache), None);
    engine.load_cache().await.unwrap();
    engine.register_oms_type(strategy_id, OmsType::Netting);

    {
        let mut cache = cache.borrow_mut();
        cache
            .add_currency(instrument.base_currency().unwrap())
            .unwrap();
        cache.add_currency(instrument.quote_currency()).unwrap();
        cache.add_instrument(instrument.clone()).unwrap();

        let balance = AccountBalance::new(
            Money::from("10000 USDT"),
            Money::from("0 USDT"),
            Money::from("10000 USDT"),
        );

        let state = AccountState::new(
            account_id,
            AccountType::Margin,
            vec![balance],
            Vec::new(),
            true,
            UUID4::new(),
            UnixNanos::default(),
            UnixNanos::default(),
            Some(instrument.quote_currency()),
        );

        cache
            .add_account(MarginAccount::new(state, true).into())
            .unwrap();
    }

    for side in sides {
        let sequence = cache
            .borrow()
            .orders_total_count(None, None, None, None, None);
        let order = OrderTestBuilder::new(OrderType::Market)
            .trader_id(trader_id)
            .strategy_id(strategy_id)
            .instrument_id(instrument_id)
            .client_order_id(ClientOrderId::from(format!("O-{sequence}")))
            .side(*side)
            .quantity(Quantity::from("1.000"))
            .build();
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
        engine.process(&TestOrderEventStubs::submitted(&order, account_id));
        let venue_order_id = VenueOrderId::from(format!("V-{sequence}"));
        engine.process(&TestOrderEventStubs::accepted(
            &order,
            account_id,
            venue_order_id,
        ));
        let order = cache
            .borrow()
            .order_owned(&order.client_order_id())
            .unwrap();
        engine.process(&TestOrderEventStubs::filled(
            &order,
            &instrument,
            Some(TradeId::from(format!("T-{sequence}"))),
            Some(position_id),
            Some(Price::from("100.00")),
            None,
            Some(LiquiditySide::Taker),
            Some(Money::from("0.10 USDT")),
            None,
            Some(account_id),
        ));
    }

    let realized_pnl = portfolio.realized_pnl(&instrument_id);

    let blobs = {
        let cache = cache.borrow();

        (0..cache.position_snapshot_count(&position_id))
            .map(|index| {
                let key = format!("{}{position_id}/{index}", CacheSnapshotRef::POSITION_PREFIX);
                cache.get(&key).unwrap().unwrap().clone()
            })
            .collect()
    };

    let orders = cache
        .borrow()
        .orders_total_count(None, None, None, None, None);
    let signed_qty = cache
        .borrow()
        .position(&position_id)
        .unwrap()
        .signed_decimal_qty();
    cache.borrow_mut().dispose();

    Session {
        orders,
        signed_qty,
        realized_pnl,
        blobs,
    }
}
