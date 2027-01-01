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

use nautilus_common::cache::Cache;
use nautilus_model::{
    enums::{OmsType, OrderSide, OrderType},
    identifiers::{ClientOrderId, Venue},
    instruments::{CryptoPerpetual, Instrument, InstrumentAny, stubs::crypto_perpetual_ethusdt},
    orders::{OrderAny, OrderTestBuilder},
    types::Quantity,
};
use rstest::fixture;

use super::IdsGenerator;

#[fixture]
pub(super) fn instrument_eth_usdt(crypto_perpetual_ethusdt: CryptoPerpetual) -> InstrumentAny {
    InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt)
}

#[fixture]
pub(super) fn market_order_buy(instrument_eth_usdt: InstrumentAny) -> OrderAny {
    OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.000"))
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-1"))
        .submit(true)
        .build()
}

pub(super) fn get_ids_generator(
    cache: Rc<RefCell<Cache>>,
    use_position_ids: bool,
    oms_type: OmsType,
) -> IdsGenerator {
    IdsGenerator::new(
        Venue::from("BINANCE"),
        oms_type,
        1,
        false,
        use_position_ids,
        cache,
    )
}

pub(super) fn build_ids_generator(venue: Venue, raw_id: u32) -> IdsGenerator {
    let cache = Rc::new(RefCell::new(Cache::default()));
    IdsGenerator::new(venue, OmsType::Netting, raw_id, false, true, cache)
}
