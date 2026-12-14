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

#![cfg(feature = "python")]

use std::{cell::RefCell, rc::Rc};

use nautilus_common::{
    cache::Cache,
    clock::VirtualClock,
    live::runner::{replace_data_event_sender, replace_exec_event_sender},
    messages::{DataEvent, ExecutionEvent},
};
use nautilus_hyperliquid::{
    common::{consts::HYPERLIQUID, enums::HyperliquidEnvironment},
    config::{HyperliquidDataClientConfig, HyperliquidExecutionClientConfig},
    factories::{HyperliquidDataClientFactory, HyperliquidExecutionClientFactory},
    python,
};
use nautilus_live::config::InstrumentProviderConfig;
use nautilus_model::identifiers::{AccountId, ClientId, TraderId};
use nautilus_network::websocket::TransportBackend;
use nautilus_system::get_global_pyo3_registry;
use pyo3::{
    IntoPyObjectExt, Py, Python,
    types::{PyAny, PyAnyMethods, PyDict, PyDictMethods, PyModule, PyTuple},
};
use rstest::rstest;
use serde_json::json;

const SMOKE_PRIVATE_KEY: &str =
    "0x59c6995e998f97a5a0044966f094538a1da6d1310dce3f687da73cf015b05d7e";

#[rstest]
fn test_hyperliquid_python_factories_extract_from_registry() {
    setup_data_event_sender();
    setup_exec_event_sender();
    Python::initialize();

    Python::attach(|py| {
        register_hyperliquid_python_module(py);
        assert_data_factory_extracts_from_python_object(py);
        assert_exec_factory_extracts_from_python_object(py);
    });
}

#[rstest]
fn test_hyperliquid_data_config_python_constructor_preserves_positional_order() {
    Python::initialize();

    Python::attach(|py| {
        let module = register_hyperliquid_python_module(py);
        let config_cls = module
            .getattr("HyperliquidDataClientConfig")
            .expect("HyperliquidDataClientConfig class should exist");

        let legacy_config: HyperliquidDataClientConfig = config_cls
            .call1((
                Option::<HyperliquidEnvironment>::None,
                Option::<String>::None,
                Option::<String>::None,
                Option::<String>::None,
                Option::<String>::None,
                Option::<u64>::None,
                Option::<u64>::None,
                17_u64,
            ))
            .expect("legacy positional constructor should succeed")
            .extract()
            .expect("legacy config should extract");

        let extended_config: HyperliquidDataClientConfig = config_cls
            .call1((
                Option::<HyperliquidEnvironment>::None,
                Option::<String>::None,
                Option::<String>::None,
                Option::<String>::None,
                Option::<String>::None,
                Option::<u64>::None,
                Option::<u64>::None,
                19_u64,
                Option::<TransportBackend>::None,
                31_u64,
                7_u64,
                23_u64,
            ))
            .expect("extended positional constructor should succeed")
            .extract()
            .expect("extended config should extract");

        // PyO3 tuple `call1` impls stop before this arity
        let recovery_args = PyTuple::new(
            py,
            [
                py.None(),
                py.None(),
                py.None(),
                py.None(),
                py.None(),
                py.None(),
                py.None(),
                obj(py, 19_u64),
                py.None(),
                obj(py, 31_u64),
                obj(py, 7_u64),
                obj(py, 23_u64),
                obj(py, true),
                obj(py, 45_u64),
                obj(py, 5_u32),
                obj(py, 42_u64),
            ],
        )
        .expect("recovery args tuple should build");
        let recovery_config: HyperliquidDataClientConfig = config_cls
            .call1(recovery_args)
            .expect("recovery positional constructor should succeed")
            .extract()
            .expect("recovery config should extract");

        assert_eq!(legacy_config.update_instruments_interval_mins, 17);
        assert_eq!(legacy_config.stale_stream_receive_timeout_secs, 120);
        assert_eq!(legacy_config.stream_health_check_interval_secs, 15);
        assert_eq!(legacy_config.stale_stream_warning_cooldown_secs, 60);
        assert_eq!(legacy_config.book_snapshot_timeout_secs, 10);
        assert_eq!(extended_config.update_instruments_interval_mins, 19);
        assert_eq!(extended_config.stale_stream_receive_timeout_secs, 31);
        assert_eq!(extended_config.stream_health_check_interval_secs, 7);
        assert_eq!(extended_config.stale_stream_warning_cooldown_secs, 23);
        assert!(!extended_config.stale_stream_recovery_enabled);
        assert_eq!(extended_config.stale_stream_recovery_cooldown_secs, 120);
        assert_eq!(extended_config.stale_stream_max_targeted_resubscribes, 3);
        assert!(recovery_config.stale_stream_recovery_enabled);
        assert_eq!(recovery_config.stale_stream_recovery_cooldown_secs, 45);
        assert_eq!(recovery_config.stale_stream_max_targeted_resubscribes, 5);
        assert_eq!(recovery_config.book_snapshot_timeout_secs, 42);
    });
}

#[rstest]
fn test_hyperliquid_book_feed_python_configuration() {
    use nautilus_hyperliquid::config::HyperliquidBookFeed;
    use pyo3::{exceptions::PyValueError, types::PyDict};

    Python::initialize();
    Python::attach(|py| {
        let module = register_hyperliquid_python_module(py);
        let cls = module.getattr("HyperliquidDataClientConfig").unwrap();
        let kwargs = PyDict::new(py);
        kwargs.set_item("book_feed", "l2").unwrap();
        let obj = cls.call((), Some(&kwargs)).unwrap();
        let config: HyperliquidDataClientConfig = obj.extract().unwrap();
        assert_eq!(config.book_feed, HyperliquidBookFeed::L2);
        assert_eq!(
            obj.getattr("book_feed")
                .unwrap()
                .extract::<String>()
                .unwrap(),
            "l2"
        );
        let default = cls.call0().unwrap();
        assert_eq!(
            default
                .getattr("book_feed")
                .unwrap()
                .extract::<String>()
                .unwrap(),
            "l2Book"
        );
        kwargs.set_item("book_feed", py.None()).unwrap();
        let explicit_none: HyperliquidDataClientConfig =
            cls.call((), Some(&kwargs)).unwrap().extract().unwrap();
        assert_eq!(explicit_none.book_feed, HyperliquidBookFeed::L2Book);
        kwargs.set_item("book_feed", "fast").unwrap();
        let error = cls.call((), Some(&kwargs)).unwrap_err();
        assert!(error.is_instance_of::<PyValueError>(py));
    });
}

#[rstest]
fn test_hyperliquid_data_config_accepts_instrument_provider() {
    Python::initialize();

    Python::attach(|py| {
        let filters = PyDict::new(py);
        filters.set_item("symbols", vec!["BTC-USD-PERP"]).unwrap();
        let provider_kwargs = PyDict::new(py);
        provider_kwargs.set_item("filters", filters).unwrap();
        let provider = py
            .get_type::<InstrumentProviderConfig>()
            .call((), Some(&provider_kwargs))
            .unwrap();
        let kwargs = PyDict::new(py);
        kwargs.set_item("instrument_provider", provider).unwrap();
        let module = register_hyperliquid_python_module(py);
        let cls = module.getattr("HyperliquidDataClientConfig").unwrap();
        let obj = cls.call((), Some(&kwargs)).unwrap();
        let config: HyperliquidDataClientConfig = obj.extract().unwrap();
        let exposed: InstrumentProviderConfig = obj
            .getattr("instrument_provider")
            .unwrap()
            .extract()
            .unwrap();

        assert_eq!(
            config.instrument_provider.filters,
            [("symbols".to_string(), json!(["BTC-USD-PERP"]))].into()
        );
        assert_eq!(exposed, config.instrument_provider);
    });
}

fn obj<'py>(py: Python<'py>, value: impl IntoPyObjectExt<'py>) -> Py<PyAny> {
    value
        .into_py_any(py)
        .expect("value should convert to a Python object")
}

fn setup_data_event_sender() {
    let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(sender);
}

fn setup_exec_event_sender() {
    let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel::<ExecutionEvent>();
    replace_exec_event_sender(sender);
}

fn register_hyperliquid_python_module(py: Python<'_>) -> pyo3::Bound<'_, PyModule> {
    let module = PyModule::new(py, "hyperliquid").expect("Hyperliquid module should be created");
    python::hyperliquid(&module).expect("Hyperliquid Python module should register");
    module
}

fn assert_data_factory_extracts_from_python_object(py: Python<'_>) {
    let factory = Py::new(py, HyperliquidDataClientFactory::new())
        .expect("factory should convert to Python object")
        .into_any();
    let config = Py::new(
        py,
        HyperliquidDataClientConfig {
            environment: HyperliquidEnvironment::Testnet,
            ..HyperliquidDataClientConfig::default()
        },
    )
    .expect("config should convert to Python object")
    .into_any();
    let registry = get_global_pyo3_registry();

    let extracted_factory = registry
        .extract_factory(py, factory)
        .expect("data factory should extract");
    let extracted_config = registry
        .extract_config(py, config)
        .expect("data config should extract");
    let hyperliquid_config = extracted_config
        .as_any()
        .downcast_ref::<HyperliquidDataClientConfig>()
        .expect("data config should downcast");
    let cache = Rc::new(RefCell::new(Cache::default()));
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let client = extracted_factory
        .create(
            "HYPERLIQUID-DATA-EXTRACTED",
            extracted_config.as_ref(),
            cache.into(),
            clock,
        )
        .expect("extracted factory should create data client");

    assert_eq!(extracted_factory.name(), HYPERLIQUID);
    assert_eq!(
        extracted_factory.config_type(),
        "HyperliquidDataClientConfig"
    );
    assert_eq!(
        hyperliquid_config.environment,
        HyperliquidEnvironment::Testnet
    );
    assert_eq!(
        client.client_id(),
        ClientId::from("HYPERLIQUID-DATA-EXTRACTED")
    );
}

fn assert_exec_factory_extracts_from_python_object(py: Python<'_>) {
    let trader_id = TraderId::from("TRADER-001");
    let account_id = AccountId::from("HYPERLIQUID-001");
    let factory = Py::new(py, HyperliquidExecutionClientFactory::new())
        .expect("factory should convert to Python object")
        .into_any();
    let config = Py::new(
        py,
        HyperliquidExecutionClientConfig {
            account_id,
            private_key: Some(SMOKE_PRIVATE_KEY.into()),
            environment: HyperliquidEnvironment::Testnet,
            scheduled_cancel_timeout_secs: Some(60),
            ..HyperliquidExecutionClientConfig::default()
        },
    )
    .expect("config should convert to Python object")
    .into_any();
    let registry = get_global_pyo3_registry();

    let extracted_factory = registry
        .extract_exec_factory(py, factory)
        .expect("exec factory should extract");
    let extracted_config = registry
        .extract_config(py, config)
        .expect("exec config should extract");
    let hyperliquid_config = extracted_config
        .as_any()
        .downcast_ref::<HyperliquidExecutionClientConfig>()
        .expect("exec config should downcast");
    let cache = Rc::new(RefCell::new(Cache::default()));
    let client = extracted_factory
        .create(
            trader_id,
            "HYPERLIQUID-EXEC-EXTRACTED",
            extracted_config.as_ref(),
            cache.into(),
            Rc::new(RefCell::new(VirtualClock::new())),
        )
        .expect("extracted factory should create exec client");

    assert_eq!(extracted_factory.name(), HYPERLIQUID);
    assert_eq!(
        extracted_factory.config_type(),
        "HyperliquidExecutionClientConfig"
    );
    assert_eq!(hyperliquid_config.account_id, account_id);
    assert_eq!(hyperliquid_config.scheduled_cancel_timeout_secs, Some(60));
    assert_eq!(
        client.client_id(),
        ClientId::from("HYPERLIQUID-EXEC-EXTRACTED")
    );
    assert_eq!(client.account_id(), account_id);
}
