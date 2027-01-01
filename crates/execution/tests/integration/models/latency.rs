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

use std::rc::Rc;

use nautilus_common::messages::execution::{CancelAllOrders, TradingCommand};
use nautilus_core::{DurationNanos, UUID4, UnixNanos};
use nautilus_execution::models::latency::{
    LatencyModel, LatencyModelAny, LatencyModelHandle, StaticLatencyModel,
};
use nautilus_model::identifiers::{InstrumentId, StrategyId, TraderId};
use rstest::rstest;

fn latency_command() -> TradingCommand {
    TradingCommand::CancelAllOrders(CancelAllOrders::new(
        TraderId::from("TEST-001"),
        None,
        StrategyId::from("S-001"),
        InstrumentId::from("AUD/USD.SIM"),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    ))
}

#[derive(Debug)]
struct CustomLatencyModel;

impl LatencyModel for CustomLatencyModel {
    fn get_insert_latency(
        &self,
        _command: &TradingCommand,
        _ts_now: UnixNanos,
    ) -> anyhow::Result<DurationNanos> {
        Ok(DurationNanos::new(11))
    }

    fn get_update_latency(
        &self,
        _command: &TradingCommand,
        _ts_now: UnixNanos,
    ) -> anyhow::Result<DurationNanos> {
        Ok(DurationNanos::new(22))
    }

    fn get_delete_latency(
        &self,
        _command: &TradingCommand,
        _ts_now: UnixNanos,
    ) -> anyhow::Result<DurationNanos> {
        Ok(DurationNanos::new(33))
    }

    fn get_base_latency(&self) -> DurationNanos {
        DurationNanos::new(44)
    }
}

#[rstest]
fn test_latency_model_handle_calls_custom_model() {
    let command = latency_command();
    let model: Rc<dyn LatencyModel> = Rc::new(CustomLatencyModel);
    let handle = LatencyModelHandle::from_rc(model);
    let cloned_handle = handle.clone();
    drop(handle);

    assert_eq!(
        cloned_handle
            .get_insert_latency(&command, UnixNanos::default())
            .unwrap(),
        DurationNanos::new(11)
    );
    assert_eq!(
        cloned_handle
            .get_update_latency(&command, UnixNanos::default())
            .unwrap(),
        DurationNanos::new(22)
    );
    assert_eq!(
        cloned_handle
            .get_delete_latency(&command, UnixNanos::default())
            .unwrap(),
        DurationNanos::new(33)
    );
    assert_eq!(cloned_handle.get_base_latency(), DurationNanos::new(44));
}

#[rstest]
fn test_latency_model_handle_from_any_preserves_model() {
    let command = latency_command();

    let model = StaticLatencyModel::new(
        DurationNanos::new(1),
        DurationNanos::new(10),
        DurationNanos::new(20),
        DurationNanos::new(30),
    );

    let handle: LatencyModelHandle = LatencyModelAny::Static(model).into();

    assert_eq!(
        handle
            .get_insert_latency(&command, UnixNanos::default())
            .unwrap(),
        DurationNanos::new(11)
    );
    assert_eq!(
        handle
            .get_update_latency(&command, UnixNanos::default())
            .unwrap(),
        DurationNanos::new(21)
    );
    assert_eq!(
        handle
            .get_delete_latency(&command, UnixNanos::default())
            .unwrap(),
        DurationNanos::new(31)
    );
    assert_eq!(handle.get_base_latency(), DurationNanos::new(1));
}

#[rstest]
fn test_static_latency_model() {
    let command = latency_command();

    let model = StaticLatencyModel::new(
        DurationNanos::from_millis(1),
        DurationNanos::from_millis(2),
        DurationNanos::from_millis(3),
        DurationNanos::from_millis(4),
    );

    // Base is added to each operation latency
    assert_eq!(
        model
            .get_insert_latency(&command, UnixNanos::default())
            .unwrap()
            .as_u64(),
        3_000_000
    );
    assert_eq!(
        model
            .get_update_latency(&command, UnixNanos::default())
            .unwrap()
            .as_u64(),
        4_000_000
    );
    assert_eq!(
        model
            .get_delete_latency(&command, UnixNanos::default())
            .unwrap()
            .as_u64(),
        5_000_000
    );
    assert_eq!(model.get_base_latency().as_u64(), 1_000_000);
}
