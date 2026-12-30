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

use nautilus_common::messages::execution::{SubmitOrder, SubmitOrderList, TradingCommand};
use nautilus_core::UUID4;
use nautilus_execution::matching_engine::inflight::InflightOrders;
use nautilus_model::{
    enums::OrderType,
    identifiers::{ClientOrderId, InstrumentId, OrderListId, StrategyId, TraderId},
    orders::{Order, OrderList, OrderTestBuilder},
    types::Quantity,
};
use rstest::rstest;

#[rstest]
#[case::single(false)]
#[case::list(true)]
fn test_first_receipt_releases_duplicate_submits(#[case] list: bool) {
    let orders: Vec<_> = ["O-1", "O-2"]
        .iter()
        .map(|id| {
            OrderTestBuilder::new(OrderType::Market)
                .instrument_id(InstrumentId::from("ETHUSDT.BINANCE"))
                .quantity(Quantity::from("1.000"))
                .client_order_id(ClientOrderId::from(*id))
                .order_list_id(OrderListId::from("OL-1"))
                .build()
        })
        .collect();

    let trader_id = TraderId::from("TRADER-001");

    let command = if list {
        TradingCommand::SubmitOrderList(SubmitOrderList::new(
            trader_id,
            None,
            StrategyId::from("STRATEGY-001"),
            OrderList::from_orders(&orders, 0.into()),
            orders
                .iter()
                .map(|order| order.init_event().clone())
                .collect(),
            None,
            None,
            None,
            UUID4::new(),
            0.into(),
            None,
            None,
        ))
    } else {
        TradingCommand::SubmitOrder(SubmitOrder::from_order(
            &orders[0],
            trader_id,
            None,
            None,
            UUID4::new(),
            0.into(),
        ))
    };

    let queue = InflightOrders::default();
    let engine = queue.clone();
    queue.insert(&command);
    queue.insert(&command);
    assert!(engine.contains(orders[0].client_order_id()));
    assert_eq!(engine.contains(orders[1].client_order_id()), list);

    queue.remove(&command);
    assert!(!engine.contains(orders[0].client_order_id()));
    assert!(!engine.contains(orders[1].client_order_id()));
    queue.remove(&command);
    assert!(!engine.contains(orders[0].client_order_id()));

    queue.insert(&command);
    queue.clear();
    assert!(!engine.contains(orders[0].client_order_id()));
    assert!(!engine.contains(orders[1].client_order_id()));
}
