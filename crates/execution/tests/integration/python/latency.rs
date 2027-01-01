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

use std::ffi::CString;

use nautilus_common::messages::execution::{CancelAllOrders, TradingCommand};
use nautilus_core::{DurationNanos, UUID4, UnixNanos};
use nautilus_execution::{
    models::latency::LatencyModel,
    python::latency::{
        PyLatencyModel, latency_model_any_to_pyobject, pyobject_to_latency_model_any,
    },
};
use nautilus_model::identifiers::{InstrumentId, StrategyId, TraderId};
use pyo3::{ffi::c_str, prelude::*, types::PyDict};
use rstest::rstest;

#[rstest]
fn test_python_latency_model_dispatches_context_and_preserves_instance() {
    Python::initialize();
    Python::attach(|py| {
        let locals = PyDict::new(py);
        locals
            .set_item("LatencyModel", py.get_type::<PyLatencyModel>())
            .unwrap();
        py.run(
            c_str!(
                r#"
class ReplayLatency(LatencyModel):
    def __init__(self, offset):
        self.offset = offset
        self.calls = []
    def get_insert_latency(self, command, ts_now):
        self.calls.append((str(command.instrument_id), command.ts_init, ts_now, "insert"))
        return self.offset + 11
    def get_update_latency(self, command, ts_now):
        self.calls.append((str(command.instrument_id), command.ts_init, ts_now, "update"))
        return self.offset + 22
    def get_delete_latency(self, command, ts_now):
        self.calls.append((str(command.instrument_id), command.ts_init, ts_now, "delete"))
        return self.offset + 33
model = ReplayLatency(100)
"#
            ),
            Some(&locals),
            None,
        )
        .unwrap();
        let obj = locals.get_item("model").unwrap().unwrap();
        let model = pyobject_to_latency_model_any(&obj).unwrap();
        let cloned = model.clone();
        assert!(
            latency_model_any_to_pyobject(py, &cloned)
                .unwrap()
                .bind(py)
                .is(&obj)
        );
        let command = TradingCommand::CancelAllOrders(CancelAllOrders::new(
            TraderId::from("TEST-001"),
            None,
            StrategyId::from("S-001"),
            InstrumentId::from("AUD/USD.SIM"),
            None,
            UUID4::new(),
            UnixNanos::new(17),
            None,
            None,
            None,
        ));
        let insert = model
            .get_insert_latency(&command, UnixNanos::new(41))
            .unwrap();
        let update = cloned
            .get_update_latency(&command, UnixNanos::new(52))
            .unwrap();
        let delete = model
            .get_delete_latency(&command, UnixNanos::new(63))
            .unwrap();
        let calls: Vec<(String, u64, u64, String)> =
            obj.getattr("calls").unwrap().extract().unwrap();
        assert_eq!(
            (insert, update, delete),
            (
                DurationNanos::new(111),
                DurationNanos::new(122),
                DurationNanos::new(133)
            )
        );
        assert_eq!(model.get_base_latency(), DurationNanos::ZERO);
        assert_eq!(
            calls,
            vec![
                ("AUD/USD.SIM".to_string(), 17, 41, "insert".to_string()),
                ("AUD/USD.SIM".to_string(), 17, 52, "update".to_string()),
                ("AUD/USD.SIM".to_string(), 17, 63, "delete".to_string()),
            ]
        );
    });
}

#[rstest]
#[case("-1")]
#[case("1.5")]
#[case("None")]
#[case("True")]
#[case("2 ** 64")]
fn test_python_latency_model_rejects_invalid_delay(#[case] value: &str) {
    Python::initialize();
    Python::attach(|py| {
        let locals = PyDict::new(py);
        locals
            .set_item("LatencyModel", py.get_type::<PyLatencyModel>())
            .unwrap();
        let source = format!(
            "type('InvalidLatency', (LatencyModel,), {{'get_delete_latency': lambda self, command, ts_now: {value}}})()"
        );
        let source = CString::new(source).unwrap();
        let obj = py.eval(&source, Some(&locals), None).unwrap();
        let model = pyobject_to_latency_model_any(&obj).unwrap();
        let command = TradingCommand::CancelAllOrders(CancelAllOrders::new(
            TraderId::from("TEST-001"),
            None,
            StrategyId::from("S-001"),
            InstrumentId::from("AUD/USD.SIM"),
            None,
            UUID4::new(),
            UnixNanos::new(17),
            None,
            None,
            None,
        ));
        let error = model
            .get_delete_latency(&command, UnixNanos::new(31))
            .unwrap_err();
        assert!(
            error
                .to_string()
                .starts_with("Python LatencyModel.get_delete_latency failed:")
        );
    });
}
