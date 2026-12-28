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

//! Execution reports held for their instrument, released through the data engine.

use std::{cell::RefCell, rc::Rc};

use nautilus_common::{
    cache::Cache,
    clock::VirtualClock,
    messages::ExecutionReport,
    msgbus::{self, MessageBus},
};
use nautilus_core::UnixNanos;
use nautilus_data::engine::DataEngine;
use nautilus_execution::engine::ExecutionEngine;
use nautilus_model::{
    data::Data,
    enums::{LiquiditySide, OrderSide},
    identifiers::{AccountId, ClientOrderId, TradeId, VenueOrderId},
    instruments::{Instrument, InstrumentAny, stubs::audusd_sim},
    orders::Order,
    reports::FillReport,
    types::{Money, Price, Quantity},
};
use rstest::rstest;

// The data engine caches a live instrument and then publishes it, which reconciles the fill
// report the execution engine held for it
#[rstest]
fn test_held_fill_report_reconciles_when_data_engine_publishes_instrument() {
    *msgbus::get_message_bus().borrow_mut() = MessageBus::default();
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));
    let exec_engine = Rc::new(RefCell::new(ExecutionEngine::new(
        clock.clone(),
        cache.clone(),
        None,
    )));
    ExecutionEngine::hold_reports_without_instrument(&exec_engine);
    let mut data_engine = DataEngine::new(clock, cache.clone(), None);
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let client_order_id = ClientOrderId::from("O-HELD");
    let report = FillReport::new(
        AccountId::from("SIM-001"),
        instrument.id(),
        VenueOrderId::from("V-HELD"),
        TradeId::from("T-001"),
        OrderSide::Buy,
        Quantity::from(50_000),
        Price::from("1.00000"),
        Money::from("0 USD"),
        LiquiditySide::Taker,
        Some(client_order_id),
        None,
        UnixNanos::new(1),
        UnixNanos::new(2),
        None,
    );

    exec_engine
        .borrow_mut()
        .reconcile_execution_report(&ExecutionReport::Fill(Box::new(report)));
    let before = cache.borrow().order_exists(&client_order_id);
    data_engine.process_data(Data::Instrument(Box::new(instrument)));

    let cache = cache.borrow();
    let order = cache.order(&client_order_id).unwrap();
    assert!(!before);
    assert_eq!(
        order.trade_ids().into_iter().copied().collect::<Vec<_>>(),
        vec![TradeId::from("T-001")]
    );
    assert_eq!(order.filled_qty(), Quantity::from(50_000));
}
