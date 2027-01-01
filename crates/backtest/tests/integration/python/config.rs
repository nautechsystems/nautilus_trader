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

use std::time::Duration;

use ahash::AHashMap;
use nautilus_backtest::config::{BacktestDataConfig, BacktestEngineConfig, BacktestVenueConfig};
use nautilus_core::string::secret::SecretString;
use nautilus_execution::matching_engine::config::OrderPriorityResetPolicy;
use nautilus_model::{
    data::NautilusDataType, identifiers::InstrumentId, python::data::PyNautilusDataType,
};
use nautilus_persistence::config::DataCatalogConfig;
use pyo3::{
    prelude::*,
    types::{PyDict, PyDictMethods},
};
use rstest::rstest;

#[rstest]
fn test_order_priority_reset_policy_python_keyword(
    #[values(
        OrderPriorityResetPolicy::PriceChange,
        OrderPriorityResetPolicy::PriceOrQuantityIncrease,
        OrderPriorityResetPolicy::AnyModify
    )]
    policy: OrderPriorityResetPolicy,
) {
    Python::initialize();
    Python::attach(|py| {
        let kwargs = PyDict::new(py);
        kwargs
            .set_item("order_priority_reset_policy", policy)
            .unwrap();
        let config = py
            .get_type::<BacktestVenueConfig>()
            .call(
                ("SIM", "NETTING", "MARGIN", vec!["1_000 USD"]),
                Some(&kwargs),
            )
            .unwrap();
        assert_eq!(
            config
                .getattr("order_priority_reset_policy")
                .unwrap()
                .extract::<OrderPriorityResetPolicy>()
                .unwrap(),
            policy
        );
        let config = config.extract::<BacktestVenueConfig>().unwrap();
        assert_eq!(config.order_priority_reset_policy(), policy);
    });
}

#[rstest]
fn test_data_config_py_new_keeps_catalog_storage_option_values() {
    Python::initialize();

    let config = Python::attach(|py| {
        let data_type =
            Bound::new(py, PyNautilusDataType::new(NautilusDataType::QuoteTick)).unwrap();
        let catalog =
            DataCatalogConfig::new("bucket/catalog".to_string(), Some("s3".to_string()), None)
                .with_storage_options(Some(AHashMap::from([(
                    "aws_secret_access_key".to_string(),
                    SecretString::from("rust-secret"),
                )])));
        let kwargs = PyDict::new(py);
        kwargs
            .set_item("instrument_id", InstrumentId::from("EUR/USD.SIM"))
            .unwrap();
        py.get_type::<BacktestDataConfig>()
            .call((data_type, catalog), Some(&kwargs))
            .unwrap()
            .extract::<BacktestDataConfig>()
            .unwrap()
    });

    assert_eq!(
        config.catalog().fs_rust_storage_options(),
        Some(&AHashMap::from([(
            "aws_secret_access_key".to_string(),
            SecretString::from("rust-secret"),
        )]))
    );
}

#[rstest]
#[case::default(None, true)]
#[case::disabled(Some(false), false)]
#[case::enabled(Some(true), true)]
fn test_data_config_py_new_sets_batch_deltas(
    #[case] batch_deltas: Option<bool>,
    #[case] expected: bool,
) {
    Python::initialize();

    Python::attach(|py| {
        let data_type = Bound::new(
            py,
            PyNautilusDataType::new(NautilusDataType::OrderBookDelta),
        )
        .unwrap();
        let catalog = DataCatalogConfig::new("catalog".to_string(), None, None);
        let kwargs = PyDict::new(py);
        kwargs
            .set_item("instrument_id", InstrumentId::from("EUR/USD.SIM"))
            .unwrap();

        if let Some(batch_deltas) = batch_deltas {
            kwargs.set_item("batch_deltas", batch_deltas).unwrap();
        }

        let py_config = py
            .get_type::<BacktestDataConfig>()
            .call((data_type, catalog), Some(&kwargs))
            .unwrap();

        assert_eq!(
            py_config
                .getattr("batch_deltas")
                .unwrap()
                .extract::<bool>()
                .unwrap(),
            expected
        );
        let config = py_config.extract::<BacktestDataConfig>().unwrap();
        assert_eq!(config.batch_deltas(), expected);
    });
}

#[rstest]
fn test_engine_config_py_new_accepts_fractional_timeouts() {
    Python::initialize();

    let config = Python::attach(|py| {
        let kwargs = PyDict::new(py);
        kwargs.set_item("timeout_connection_secs", 1.5).unwrap();
        kwargs
            .set_item("timeout_reconciliation_secs", 2.25)
            .unwrap();
        kwargs.set_item("timeout_portfolio_secs", 0.5).unwrap();
        kwargs.set_item("timeout_disconnection_secs", 0.0).unwrap();
        kwargs.set_item("delay_post_stop_secs", 3.75).unwrap();
        py.get_type::<BacktestEngineConfig>()
            .call((), Some(&kwargs))
            .unwrap()
            .extract::<BacktestEngineConfig>()
            .unwrap()
    });

    assert_eq!(config.timeout_connection, Duration::from_millis(1500));
    assert_eq!(config.timeout_reconciliation, Duration::from_millis(2250));
    assert_eq!(config.timeout_portfolio, Duration::from_millis(500));
    assert_eq!(config.timeout_disconnection, Duration::ZERO);
    assert_eq!(config.delay_post_stop, Duration::from_millis(3750));
}

#[rstest]
#[case(-1.0, "non-negative finite")]
#[case(f64::NAN, "non-negative finite")]
#[case(f64::INFINITY, "non-negative finite")]
#[case(18_446_744_074.5, "u64 nanoseconds")]
#[case(1e20, "u64 nanoseconds")]
fn test_engine_config_py_new_rejects_invalid_timeout(
    #[case] timeout: f64,
    #[case] expected_msg: &str,
) {
    Python::initialize();

    let message = Python::attach(|py| {
        let kwargs = PyDict::new(py);
        kwargs.set_item("timeout_connection_secs", timeout).unwrap();
        py.get_type::<BacktestEngineConfig>()
            .call((), Some(&kwargs))
            .unwrap_err()
            .to_string()
    });

    assert!(message.contains("timeout_connection_secs"));
    assert!(message.contains(expected_msg));
}
