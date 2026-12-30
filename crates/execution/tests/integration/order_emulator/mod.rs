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

mod cancellation;
mod commands;
#[path = "../../common/order_emulator.rs"]
mod fixtures;
mod market_data;
mod release;
mod startup;
mod subscriptions;
mod trailing;

use std::{cell::RefCell, rc::Rc};

use nautilus_common::{
    cache::Cache,
    clock::{Clock, VirtualClock},
    messages::{
        data::{DataCommand, SubscribeCommand, UnsubscribeCommand},
        execution::{
            CancelAllOrders, CancelOrder, ModifyOrder, SubmitOrder, SubmitOrderList, TradingCommand,
        },
    },
    msgbus::{
        self, MessagingSwitchboard, TypedHandler, TypedIntoHandler,
        stubs::{get_any_saving_handler, get_typed_into_message_saving_handler},
        switchboard::{
            get_event_order_topic, get_order_canceled_topic, get_quotes_topic, get_trades_topic,
        },
    },
};
use nautilus_core::{Params, UUID4, UnixNanos};
use nautilus_execution::order_emulator::emulator::OrderEmulator;
use nautilus_model::{
    data::QuoteTick,
    enums::{
        ContingencyType, OmsType, OrderSide, OrderStatus, OrderType, TimeInForce,
        TrailingOffsetType, TriggerType,
    },
    events::{OrderEmulated, OrderEventAny, OrderInitialized},
    identifiers::{
        AccountId, ClientId, ClientOrderId, ExecAlgorithmId, InstrumentId, OrderListId, PositionId,
        StrategyId, Symbol, TradeId, TraderId, VenueOrderId,
    },
    instruments::{
        CryptoPerpetual, Instrument, InstrumentAny, SyntheticInstrument,
        stubs::{btcusd_bybit, crypto_perpetual_ethusdt, futures_spread_es},
    },
    orders::{
        Order, OrderAny, OrderList, OrderTestBuilder,
        stubs::{OrderFilledTestBuilder, TestOrderEventStubs},
    },
    position::Position,
    types::{Price, Quantity},
};
use rstest::rstest;
use rust_decimal_macros::dec;
use ustr::Ustr;

use self::fixtures::*;
use crate::cache_database::FailNthAddOrderDatabase;

fn submit_command(order: &OrderAny) -> TradingCommand {
    TradingCommand::SubmitOrder(SubmitOrder::new(
        order.trader_id(),
        None,
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        order.init_event().clone(),
        None,
        None,
        None,
        UUID4::new(),
        0.into(),
        None, // correlation_id
        None, // causation_id
    ))
}
