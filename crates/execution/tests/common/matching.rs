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

use nautilus_model::{
    enums::{OrderSide, OrderType, TriggerType},
    events::{OrderEventAny, OrderInitialized, order::spec::OrderInitializedSpec},
    identifiers::{ClientOrderId, InstrumentId},
    orders::{OrderAny, PassiveOrderAny},
    types::{Price, Quantity},
};

use super::{OrderMatchingCore, RestingOrder};

pub(super) fn create_matching_core(
    instrument_id: InstrumentId,
    price_increment: Price,
) -> OrderMatchingCore {
    OrderMatchingCore::new(instrument_id, price_increment)
}

pub(super) fn order_from_init(spec: OrderInitialized) -> OrderAny {
    OrderAny::from_events(vec![OrderEventAny::Initialized(spec)]).unwrap()
}

pub(super) fn limit_order(side: OrderSide, price: &str, id: &str) -> RestingOrder {
    let order = order_from_init(
        OrderInitializedSpec::builder()
            .client_order_id(ClientOrderId::from(id))
            .order_type(OrderType::Limit)
            .order_side(side)
            .quantity(Quantity::from("10"))
            .price(Price::from(price))
            .build(),
    );
    RestingOrder::from(&PassiveOrderAny::try_from(order).unwrap())
}

pub(super) fn stop_order(side: OrderSide, trigger: &str, id: &str) -> RestingOrder {
    let order = order_from_init(
        OrderInitializedSpec::builder()
            .client_order_id(ClientOrderId::from(id))
            .order_type(OrderType::StopMarket)
            .order_side(side)
            .quantity(Quantity::from("10"))
            .trigger_price(Price::from(trigger))
            .trigger_type(TriggerType::Default)
            .build(),
    );
    RestingOrder::from(&PassiveOrderAny::try_from(order).unwrap())
}

pub(super) fn pending_order(side: OrderSide, id: &str) -> RestingOrder {
    RestingOrder::new(
        ClientOrderId::from(id),
        side,
        OrderType::MarketToLimit,
        None,
        None,
        true,
    )
}
