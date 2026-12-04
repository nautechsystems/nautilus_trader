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

use std::{cell::RefCell, rc::Rc, sync::Arc};

use nautilus_common::{
    cache::{Cache, CacheView},
    clock::VirtualClock,
    live::set_data_event_sender,
    messages::DataEvent,
};
use nautilus_model::{
    data::{CustomData, DataType},
    identifiers::{ClientId, InstrumentId},
};
use pyo3::{exceptions::PyTypeError, types::PyDict};
use rstest::rstest;
use serde_json::{Value, json};

use super::*;
use crate::instruments::AperiodicInstrument;

#[rstest]
fn test_python_factory_extracts_config_and_constructs_client() {
    Python::initialize();
    Python::attach(|py| {
        let module = pyo3::wrap_pymodule!(super::aperiodic)(py);
        let module = module.bind(py);
        let factory = module
            .getattr("AperiodicDataClientFactory")
            .unwrap()
            .call0()
            .unwrap();
        let config_class = module.getattr("AperiodicDataClientConfig").unwrap();
        let registry = get_global_pyo3_registry();
        let defaults = registry
            .extract_config(py, config_class.call0().unwrap().unbind())
            .unwrap();

        assert_eq!(
            defaults
                .as_any()
                .downcast_ref::<AperiodicDataClientConfig>(),
            Some(&AperiodicDataClientConfig::default()),
        );

        let kwargs = PyDict::new(py);
        for (name, value) in [
            ("api_key", "test-key"),
            ("base_url_http", "http://127.0.0.1:8001/api/v1"),
            ("base_url_ws", "ws://127.0.0.1:8002/v1/stream"),
            ("base_url_http_binance", "http://127.0.0.1:8003"),
        ] {
            kwargs.set_item(name, value).unwrap();
        }

        kwargs.set_item("publish_instrument", false).unwrap();
        let config = registry
            .extract_config(py, config_class.call((), Some(&kwargs)).unwrap().unbind())
            .unwrap();
        let expected = AperiodicDataClientConfig::builder()
            .api_key("test-key".to_string().into())
            .base_url_http("http://127.0.0.1:8001/api/v1".into())
            .base_url_ws("ws://127.0.0.1:8002/v1/stream".into())
            .base_url_http_binance("http://127.0.0.1:8003".into())
            .publish_instrument(false)
            .build();

        assert_eq!(
            config.as_any().downcast_ref::<AperiodicDataClientConfig>(),
            Some(&expected),
        );

        let factory = registry.extract_factory(py, factory.unbind()).unwrap();
        let cache = CacheView::new(Rc::new(RefCell::new(Cache::default())));
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
        set_data_event_sender(sender);
        let client = factory
            .create("APERIODIC-TEST", &*config, cache, clock)
            .unwrap();

        assert_eq!(factory.name(), "APERIODIC");
        assert_eq!(client.client_id(), ClientId::from("APERIODIC-TEST"));
        assert!(!client.is_connected());

        kwargs.set_item("timeout", 10).unwrap();
        let err = config_class.call((), Some(&kwargs)).unwrap_err();
        assert!(err.is_instance_of::<PyTypeError>(py));
        assert!(
            err.to_string()
                .contains("unexpected keyword argument 'timeout'")
        );
    });
}

#[rstest]
#[case::unknown_toxicity(None)]
#[case::measured_toxicity(Some(0.125))]
fn test_python_custom_data_exposes_native_flow(#[case] toxicity: Option<f64>) {
    Python::initialize();
    Python::attach(|py| {
        let _module = pyo3::wrap_pymodule!(super::aperiodic)(py);
        let frames: Value =
            serde_json::from_str(include_str!("../../test_data/stream.json")).unwrap();

        let snapshot = frames
            .as_array()
            .unwrap()
            .iter()
            .find(|frame| {
                frame["channel"] == "flow.binance-futures.1m" && frame["snapshot"] == true
            })
            .unwrap();

        let instrument = AperiodicInstrument::BinanceBtcUsdt;
        let ts_event: u64 = 1_785_628_860_000_000_000;
        let ts_init = ts_event + 7;
        let mut payload = snapshot["data"].clone();
        payload["instrument_id"] = json!(instrument.instrument_id());
        payload["ts_event"] = json!(ts_event);
        payload["ts_init"] = json!(ts_init);
        payload["flow_toxicity_score"] = json!(toxicity);
        let expected: AperiodicFlow = serde_json::from_value(payload).unwrap();

        let data_type = AperiodicDataset::Flow.data_type(instrument);
        let custom = CustomData::new(Arc::new(expected.clone()), data_type.clone());
        let wrapped = Py::new(py, custom).unwrap();
        let wrapped = wrapped.bind(py);
        let payload = wrapped.getattr("data").unwrap();

        assert!(payload.is_instance_of::<AperiodicFlow>());
        assert_eq!(
            wrapped
                .getattr("data_type")
                .unwrap()
                .extract::<DataType>()
                .unwrap(),
            data_type
        );

        assert_eq!(
            wrapped
                .getattr("ts_event")
                .unwrap()
                .extract::<u64>()
                .unwrap(),
            ts_event,
        );
        assert_eq!(
            wrapped
                .getattr("ts_init")
                .unwrap()
                .extract::<u64>()
                .unwrap(),
            ts_init,
        );
        assert_eq!(
            payload
                .getattr("instrument_id")
                .unwrap()
                .extract::<InstrumentId>()
                .unwrap(),
            instrument.instrument_id(),
        );
        assert_eq!(
            payload
                .getattr("source")
                .unwrap()
                .extract::<AperiodicRowSource>()
                .unwrap(),
            AperiodicRowSource::Unspecified,
        );

        let decimal = py.import("decimal").unwrap().getattr("Decimal").unwrap();
        let json = py.import("json").unwrap();
        let expected = serde_json::to_value(expected).unwrap();
        for (name, value) in expected.as_object().unwrap() {
            if matches!(name.as_str(), "instrument_id" | "source") {
                continue;
            }

            let expected = match value {
                Value::String(value) => decimal.call1((value,)),
                _ => json.call_method1("loads", (value.to_string(),)),
            }
            .unwrap();

            let actual = payload.getattr(name).unwrap();

            assert!(actual.get_type().is(expected.get_type()), "{name}");
            assert!(actual.eq(&expected).unwrap(), "{name}");
        }

        let custom_data = py.get_type::<CustomData>();
        let rewrapped = custom_data
            .call1((wrapped.getattr("data_type").unwrap(), payload))
            .unwrap();

        for wrapper in [wrapped.as_any(), &rewrapped] {
            let bytes = wrapper.call_method0("to_json_bytes").unwrap();
            let restored = custom_data
                .call_method1("from_json_bytes", (bytes,))
                .unwrap();

            assert!(restored.eq(wrapped).unwrap());
        }
    });
}
