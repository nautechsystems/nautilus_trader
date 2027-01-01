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

use nautilus_execution::python::execution;
use nautilus_model::identifiers::ClientId;
use pyo3::{
    exceptions::PyValueError,
    prelude::*,
    types::{PyDict, PyModule},
};
use rstest::rstest;

#[rstest]
fn test_execution_engine_config_python_getters_and_overrides() {
    Python::initialize();

    Python::attach(|py| {
        let module = PyModule::new(py, "execution").unwrap();
        execution(py, &module).unwrap();
        let cls = module.getattr("ExecutionEngineConfig").unwrap();

        let defaults = cls.call0().unwrap();
        assert!(
            defaults
                .getattr("load_cache")
                .unwrap()
                .extract::<bool>()
                .unwrap()
        );
        assert!(
            !defaults
                .getattr("manage_own_order_books")
                .unwrap()
                .extract::<bool>()
                .unwrap()
        );
        assert!(
            !defaults
                .getattr("snapshot_orders")
                .unwrap()
                .extract::<bool>()
                .unwrap()
        );
        assert!(
            !defaults
                .getattr("snapshot_positions")
                .unwrap()
                .extract::<bool>()
                .unwrap()
        );
        assert!(
            defaults
                .getattr("snapshot_positions_interval_secs")
                .unwrap()
                .extract::<Option<f64>>()
                .unwrap()
                .is_none()
        );
        assert!(
            !defaults
                .getattr("carry_replay_events_on_reopen")
                .unwrap()
                .extract::<bool>()
                .unwrap()
        );
        assert!(
            !defaults
                .getattr("allow_overfills")
                .unwrap()
                .extract::<bool>()
                .unwrap()
        );
        assert!(
            defaults
                .getattr("external_clients")
                .unwrap()
                .extract::<Option<Vec<ClientId>>>()
                .unwrap()
                .is_none()
        );
        assert!(
            defaults
                .getattr("purge_closed_orders_interval_mins")
                .unwrap()
                .extract::<Option<u32>>()
                .unwrap()
                .is_none()
        );
        assert!(
            defaults
                .getattr("purge_closed_orders_buffer_mins")
                .unwrap()
                .extract::<Option<u32>>()
                .unwrap()
                .is_none()
        );
        assert!(
            defaults
                .getattr("purge_closed_positions_interval_mins")
                .unwrap()
                .extract::<Option<u32>>()
                .unwrap()
                .is_none()
        );
        assert!(
            defaults
                .getattr("purge_closed_positions_buffer_mins")
                .unwrap()
                .extract::<Option<u32>>()
                .unwrap()
                .is_none()
        );
        assert!(
            defaults
                .getattr("purge_account_events_interval_mins")
                .unwrap()
                .extract::<Option<u32>>()
                .unwrap()
                .is_none()
        );
        assert!(
            defaults
                .getattr("purge_account_events_lookback_mins")
                .unwrap()
                .extract::<Option<u32>>()
                .unwrap()
                .is_none()
        );
        assert!(
            !defaults
                .getattr("purge_from_database")
                .unwrap()
                .extract::<bool>()
                .unwrap()
        );
        assert!(
            !defaults
                .getattr("debug")
                .unwrap()
                .extract::<bool>()
                .unwrap()
        );

        let client_id = ClientId::from("EXEC-001");
        let kwargs = PyDict::new(py);
        kwargs.set_item("load_cache", false).unwrap();
        kwargs.set_item("manage_own_order_books", true).unwrap();
        kwargs.set_item("snapshot_orders", true).unwrap();
        kwargs.set_item("snapshot_positions", true).unwrap();
        kwargs
            .set_item("snapshot_positions_interval_secs", 5.5_f64)
            .unwrap();
        kwargs
            .set_item("carry_replay_events_on_reopen", true)
            .unwrap();
        kwargs.set_item("allow_overfills", true).unwrap();
        kwargs
            .set_item("external_clients", vec![client_id])
            .unwrap();
        kwargs
            .set_item("purge_closed_orders_interval_mins", 1_u32)
            .unwrap();
        kwargs
            .set_item("purge_closed_orders_buffer_mins", 2_u32)
            .unwrap();
        kwargs
            .set_item("purge_closed_positions_interval_mins", 3_u32)
            .unwrap();
        kwargs
            .set_item("purge_closed_positions_buffer_mins", 4_u32)
            .unwrap();
        kwargs
            .set_item("purge_account_events_interval_mins", 5_u32)
            .unwrap();
        kwargs
            .set_item("purge_account_events_lookback_mins", 6_u32)
            .unwrap();
        kwargs.set_item("purge_from_database", true).unwrap();
        kwargs.set_item("debug", true).unwrap();

        let config = cls.call((), Some(&kwargs)).unwrap();
        assert!(
            !config
                .getattr("load_cache")
                .unwrap()
                .extract::<bool>()
                .unwrap()
        );
        assert!(
            config
                .getattr("manage_own_order_books")
                .unwrap()
                .extract::<bool>()
                .unwrap()
        );
        assert!(
            config
                .getattr("snapshot_orders")
                .unwrap()
                .extract::<bool>()
                .unwrap()
        );
        assert!(
            config
                .getattr("snapshot_positions")
                .unwrap()
                .extract::<bool>()
                .unwrap()
        );
        let interval = config
            .getattr("snapshot_positions_interval_secs")
            .unwrap()
            .extract::<Option<f64>>()
            .unwrap()
            .unwrap();
        assert!((interval - 5.5).abs() < f64::EPSILON);
        assert!(
            config
                .getattr("carry_replay_events_on_reopen")
                .unwrap()
                .extract::<bool>()
                .unwrap()
        );
        assert!(
            config
                .getattr("allow_overfills")
                .unwrap()
                .extract::<bool>()
                .unwrap()
        );
        assert_eq!(
            config
                .getattr("external_clients")
                .unwrap()
                .extract::<Option<Vec<ClientId>>>()
                .unwrap(),
            Some(vec![client_id])
        );
        assert_eq!(
            config
                .getattr("purge_closed_orders_interval_mins")
                .unwrap()
                .extract::<Option<u32>>()
                .unwrap(),
            Some(1)
        );
        assert_eq!(
            config
                .getattr("purge_closed_orders_buffer_mins")
                .unwrap()
                .extract::<Option<u32>>()
                .unwrap(),
            Some(2)
        );
        assert_eq!(
            config
                .getattr("purge_closed_positions_interval_mins")
                .unwrap()
                .extract::<Option<u32>>()
                .unwrap(),
            Some(3)
        );
        assert_eq!(
            config
                .getattr("purge_closed_positions_buffer_mins")
                .unwrap()
                .extract::<Option<u32>>()
                .unwrap(),
            Some(4)
        );
        assert_eq!(
            config
                .getattr("purge_account_events_interval_mins")
                .unwrap()
                .extract::<Option<u32>>()
                .unwrap(),
            Some(5)
        );
        assert_eq!(
            config
                .getattr("purge_account_events_lookback_mins")
                .unwrap()
                .extract::<Option<u32>>()
                .unwrap(),
            Some(6)
        );
        assert!(
            config
                .getattr("purge_from_database")
                .unwrap()
                .extract::<bool>()
                .unwrap()
        );
        assert!(config.getattr("debug").unwrap().extract::<bool>().unwrap());
    });
}

#[rstest]
#[case("snapshot_positions_interval_secs", 0.0_f64)]
#[case("snapshot_positions_interval_secs", -1.0_f64)]
fn test_execution_engine_config_python_rejects_invalid_snapshot_interval(
    #[case] field: &str,
    #[case] value: f64,
) {
    Python::initialize();

    Python::attach(|py| {
        let module = PyModule::new(py, "execution").unwrap();
        execution(py, &module).unwrap();
        let cls = module.getattr("ExecutionEngineConfig").unwrap();
        let kwargs = PyDict::new(py);
        kwargs.set_item(field, value).unwrap();

        let err = cls.call((), Some(&kwargs)).unwrap_err();
        assert!(err.is_instance_of::<PyValueError>(py));
        assert!(err.value(py).to_string().contains("must be a positive"));
    });
}

#[rstest]
#[case("purge_closed_orders_interval_mins")]
#[case("purge_closed_positions_interval_mins")]
#[case("purge_account_events_interval_mins")]
fn test_execution_engine_config_python_rejects_zero_purge_interval(#[case] field: &str) {
    Python::initialize();

    Python::attach(|py| {
        let module = PyModule::new(py, "execution").unwrap();
        execution(py, &module).unwrap();
        let cls = module.getattr("ExecutionEngineConfig").unwrap();
        let kwargs = PyDict::new(py);
        kwargs.set_item(field, 0_u32).unwrap();

        let err = cls.call((), Some(&kwargs)).unwrap_err();
        assert!(err.is_instance_of::<PyValueError>(py));
        assert!(err.value(py).to_string().contains("must be a positive"));
    });
}
