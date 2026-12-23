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
use nautilus_core::UnixNanos;
use nautilus_execution::{
    models::fee::FeeModel,
    python::fee::{PyFeeModel, pyobject_to_fee_model_handle},
};
use nautilus_model::{
    enums::{LiquiditySide, OrderSide, OrderType},
    identifiers::{AccountId, ClientId, InstrumentId, TraderId},
    instruments::{Instrument, InstrumentAny},
    orders::{builder::OrderTestBuilder, stubs::TestOrderStubs},
    python::{
        instruments::{instrument_any_to_pyobject, pyobject_to_instrument_any},
        orders::order_any_to_pyobject,
    },
    types::{Money, Price, Quantity},
};
use nautilus_polymarket::{
    common::consts::POLYMARKET,
    config::{
        PolymarketDataClientConfig, PolymarketExecutionClientConfig,
        PolymarketInstrumentProviderConfig,
    },
    data_types::PolymarketCryptoTwap,
    factories::{PolymarketDataClientFactory, PolymarketExecutionClientFactory},
    http::{
        models::GammaMarket,
        parse::{create_instrument_from_def, parse_gamma_market},
    },
    python,
};
use nautilus_system::get_global_pyo3_registry;
use pyo3::{
    Bound, Py, PyAny, Python,
    types::{PyAnyMethods, PyModule, PyString},
};
use rstest::rstest;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;

const SMOKE_PRIVATE_KEY: &str =
    "0x59c6995e998f97a5a0044966f094538a1da6d1310dce3f687da73cf015b05d7e";
const SMOKE_API_KEY: &str = "test_key";
const SMOKE_API_SECRET: &str = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
const SMOKE_PASSPHRASE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

#[rstest]
fn test_polymarket_python_factories_extract_from_registry() {
    setup_data_event_sender();
    setup_exec_event_sender();
    Python::initialize();

    Python::attach(|py| {
        register_polymarket_python_module(py);
        assert_data_factory_extracts_from_python_object(py);
        assert_exec_factory_extracts_from_python_object(py);
    });
}

#[rstest]
fn test_polymarket_python_module_registers_data_loader() {
    Python::initialize();

    Python::attach(|py| {
        let module = PyModule::new(py, "polymarket").expect("Polymarket module should be created");
        python::polymarket(py, &module).expect("Polymarket Python module should register");
        let loader = module
            .getattr("PolymarketDataLoader")
            .expect("PolymarketDataLoader should be registered");

        assert_eq!(
            loader
                .getattr("__name__")
                .expect("loader name")
                .extract::<String>()
                .expect("string loader name"),
            "PolymarketDataLoader",
        );
        assert!(loader.getattr("from_market_slug").is_ok());
        assert!(loader.getattr("query_events").is_ok());
    });
}

#[rstest]
fn test_polymarket_crypto_twap_python_value_is_exact_decimal_string() {
    Python::initialize();

    Python::attach(|py| {
        let twap = Py::new(
            py,
            PolymarketCryptoTwap::new(
                "alphausd".to_string(),
                "chainlink".to_string(),
                60,
                dec!(123.456789012345678901),
                1_772_752_581_815,
                1_772_752_582_004,
                UnixNanos::from_millis(1_772_752_581_815),
                UnixNanos::from_millis(1_772_752_582_005),
            ),
        )
        .expect("PolymarketCryptoTwap should construct");
        let value = twap
            .bind(py)
            .getattr("value")
            .expect("TWAP value should be exposed");

        assert!(value.is_instance_of::<PyString>());
        assert_eq!(
            value.extract::<String>().expect("exact decimal string"),
            "123.456789012345678901"
        );
        let twap = twap.bind(py);
        assert_eq!(
            twap.getattr("symbol").unwrap().extract::<String>().unwrap(),
            "alphausd"
        );
        assert_eq!(
            twap.getattr("source").unwrap().extract::<String>().unwrap(),
            "chainlink"
        );
        assert_eq!(
            twap.getattr("window_seconds")
                .unwrap()
                .extract::<u32>()
                .unwrap(),
            60
        );
        assert_eq!(
            twap.getattr("observation_timestamp_ms")
                .unwrap()
                .extract::<u64>()
                .unwrap(),
            1_772_752_581_815
        );
        assert_eq!(
            twap.getattr("message_timestamp_ms")
                .unwrap()
                .extract::<u64>()
                .unwrap(),
            1_772_752_582_004
        );
        assert_eq!(
            twap.getattr("ts_event").unwrap().extract::<u64>().unwrap(),
            1_772_752_581_815_000_000
        );
        assert_eq!(
            twap.getattr("ts_init").unwrap().extract::<u64>().unwrap(),
            1_772_752_582_005_000_000
        );
    });
}

#[rstest]
fn test_polymarket_python_fee_model_uses_runtime_handle() {
    Python::initialize();

    Python::attach(|py| {
        let module = PyModule::new(py, "polymarket").expect("Polymarket module should be created");
        python::polymarket(py, &module).expect("Polymarket Python module should register");
        let model = module
            .getattr("PolymarketFeeModel")
            .expect("PolymarketFeeModel should be registered")
            .call0()
            .expect("PolymarketFeeModel should construct");
        let handle = pyobject_to_fee_model_handle(&model).expect("fee model should extract");
        let instrument = fee_instrument();
        let py_instrument = instrument_any_to_pyobject(py, instrument.clone()).unwrap();
        assert_python_fee_model_commissions(&model, py_instrument.bind(py), dec!(-0.25), dec!(1));
        let order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .price(Price::from("0.50"))
            .quantity(Quantity::from("100"))
            .build();
        let order = TestOrderStubs::make_filled_order(&order, &instrument, LiquiditySide::Maker);

        let commission = handle
            .get_commission(
                &order,
                Quantity::from("100"),
                Price::from("0.50"),
                &instrument,
                None,
            )
            .unwrap();

        assert!(model.is_instance_of::<PyFeeModel>());
        assert_eq!(commission.as_decimal(), dec!(-0.25));
        assert_eq!(commission.currency, instrument.quote_currency());
    });
}

fn assert_python_fee_model_commissions(
    model: &Bound<'_, PyAny>,
    py_instrument: &Bound<'_, PyAny>,
    maker_commission: Decimal,
    taker_commission: Decimal,
) {
    let py = model.py();
    let instrument = pyobject_to_instrument_any(py, py_instrument.clone().unbind()).unwrap();
    let quantity = Quantity::from("100");
    let price = Price::from("0.50");
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .price(price)
        .quantity(quantity)
        .build();

    for (side, expected) in [
        (LiquiditySide::Maker, maker_commission),
        (LiquiditySide::Taker, taker_commission),
    ] {
        let order = TestOrderStubs::make_filled_order(&order, &instrument, side);
        let py_order = order_any_to_pyobject(py, order).unwrap();
        let commission: Money = model
            .call_method1("get_commission", (py_order, quantity, price, py_instrument))
            .unwrap()
            .extract()
            .unwrap();

        assert_eq!(commission.as_decimal(), expected);
        assert_eq!(commission.currency, instrument.quote_currency());
    }
}

fn setup_data_event_sender() {
    let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(sender);
}

fn setup_exec_event_sender() {
    let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel::<ExecutionEvent>();
    replace_exec_event_sender(sender);
}

fn register_polymarket_python_module(py: Python<'_>) {
    let module = PyModule::new(py, "polymarket").expect("Polymarket module should be created");
    python::polymarket(py, &module).expect("Polymarket Python module should register");
}

fn assert_data_factory_extracts_from_python_object(py: Python<'_>) {
    let factory = Py::new(py, PolymarketDataClientFactory)
        .expect("factory should convert to Python object")
        .into_any();
    let config = Py::new(py, PolymarketDataClientConfig::default())
        .expect("config should convert to Python object")
        .into_any();
    let registry = get_global_pyo3_registry();

    let extracted_factory = registry
        .extract_factory(py, factory)
        .expect("data factory should extract");
    let extracted_config = registry
        .extract_config(py, config)
        .expect("data config should extract");
    let polymarket_config = extracted_config
        .as_any()
        .downcast_ref::<PolymarketDataClientConfig>()
        .expect("data config should downcast");
    let cache = Rc::new(RefCell::new(Cache::default()));
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let client = extracted_factory
        .create(
            "POLYMARKET-DATA-EXTRACTED",
            extracted_config.as_ref(),
            cache.into(),
            clock,
        )
        .expect("extracted factory should create data client");

    assert_eq!(extracted_factory.name(), POLYMARKET);
    assert_eq!(
        extracted_factory.config_type(),
        "PolymarketDataClientConfig"
    );
    assert!(polymarket_config.auto_load_missing_instruments);
    assert_eq!(
        client.client_id(),
        ClientId::from("POLYMARKET-DATA-EXTRACTED")
    );
}

fn assert_exec_factory_extracts_from_python_object(py: Python<'_>) {
    let trader_id = TraderId::from("TRADER-001");
    let account_id = AccountId::from("POLYMARKET-001");
    let scoped = InstrumentId::from(format!("0x{}-123.POLYMARKET", "a".repeat(64)));
    let factory = Py::new(py, PolymarketExecutionClientFactory)
        .expect("factory should convert to Python object")
        .into_any();

    let config = Py::new(
        py,
        PolymarketExecutionClientConfig {
            account_id,
            private_key: Some(SMOKE_PRIVATE_KEY.into()),
            api_key: Some(SMOKE_API_KEY.into()),
            api_secret: Some(SMOKE_API_SECRET.into()),
            passphrase: Some(SMOKE_PASSPHRASE.into()),
            heartbeat_enabled: true,
            instrument_config: Some(PolymarketInstrumentProviderConfig {
                load_ids: Some(vec![scoped]),
                ..Default::default()
            }),
            ..PolymarketExecutionClientConfig::default()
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
    let polymarket_config = extracted_config
        .as_any()
        .downcast_ref::<PolymarketExecutionClientConfig>()
        .expect("exec config should downcast");
    let cache = Rc::new(RefCell::new(Cache::default()));
    let client = extracted_factory
        .create(
            trader_id,
            "POLYMARKET-EXEC-EXTRACTED",
            extracted_config.as_ref(),
            cache.into(),
            Rc::new(RefCell::new(VirtualClock::new())),
        )
        .expect("extracted factory should create exec client");

    assert_eq!(extracted_factory.name(), POLYMARKET);
    assert_eq!(
        extracted_factory.config_type(),
        "PolymarketExecutionClientConfig"
    );
    assert_eq!(polymarket_config.account_id, account_id);
    assert!(polymarket_config.heartbeat_enabled);
    assert_eq!(
        polymarket_config.reconciliation_load_ids(),
        Some([scoped].as_slice())
    );
    assert_eq!(
        client.client_id(),
        ClientId::from("POLYMARKET-EXEC-EXTRACTED")
    );
    assert_eq!(client.account_id(), account_id);
}

fn fee_instrument() -> InstrumentAny {
    let market: GammaMarket = serde_json::from_str(include_str!(
        "../../test_data/gamma_market_fee_politics.json"
    ))
    .unwrap();
    let mut def = parse_gamma_market(&market).unwrap().remove(0);
    def.fee_schedule = market.fee_schedule;
    def.fee_schedule.as_mut().unwrap().rebate_rate = dec!(0.25);
    create_instrument_from_def(&def, UnixNanos::from("2026-11-20T23:58:59Z")).unwrap()
}

mod fee_loader {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use axum::{Router, routing::get};
    use pyo3::{
        Python,
        ffi::c_str,
        types::{PyAnyMethods, PyDict, PyDictMethods, PyModule},
    };
    use rstest::rstest;
    use rust_decimal::Decimal;
    use serde_json::{Value, json};

    use super::assert_python_fee_model_commissions;

    #[rstest]
    #[case(false, "0", "0")]
    #[case(true, "0", "0")]
    #[case(false, "0.01", "0.25")]
    #[case(true, "0.01", "0.25")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn build_loader_uses_gamma_taker_rate_without_clob_fee_rate(
        #[case] missing_schedule: bool,
        #[case] expected_rate: &str,
        #[case] expected_taker_commission: Decimal,
    ) {
        Python::initialize();
        let calls = Arc::new(AtomicUsize::new(0));
        let asserted = calls.clone();
        let mut market: Value = serde_json::from_str(include_str!(
            "../../test_data/gamma_market_fee_politics.json"
        ))
        .unwrap();
        market["conditionId"] = "0xcondition".into();
        market["clobTokenIds"] = json!("[\"101\",\"202\"]");
        market["feeSchedule"]["rate"] = serde_json::from_str(expected_rate).unwrap();
        market["feeSchedule"]["rebateRate"] = json!(0.25);
        let recovery = json!({"markets": [market.clone()]}).to_string();

        if missing_schedule {
            market["feeSchedule"] = Value::Null;
        }

        let initial = serde_json::to_string(&market).unwrap();
        let mut details: Value =
            serde_json::from_str(include_str!("../../test_data/clob_market_response.json"))
                .unwrap();
        details["condition_id"] = "0xcondition".into();
        details["tokens"] = json!([
            {"token_id": "101", "outcome": "Yes", "winner": true},
            {"token_id": "202", "outcome": "No", "winner": false}
        ]);
        let details = details.to_string();

        let router = Router::new()
            .route(
                "/markets/slug/test-market",
                get(move || {
                    let initial = initial.clone();
                    async move { initial }
                }),
            )
            .route(
                "/markets/keyset",
                get(move || {
                    let recovery = recovery.clone();
                    async move { recovery }
                }),
            )
            .route(
                "/markets/0xcondition",
                get(move || {
                    let details = details.clone();
                    async move { details }
                }),
            )
            .route(
                "/fee-rate",
                get(move || {
                    let calls = calls.clone();
                    async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        include_str!("../../test_data/clob_fee_rate_response_nonzero.json")
                    }
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        Python::attach(|py| {
            let module = PyModule::new(py, "polymarket").unwrap();
            nautilus_polymarket::python::polymarket(py, &module).unwrap();
            let globals = PyDict::new(py);
            globals
                .set_item(
                    "PolymarketDataLoader",
                    module.getattr("PolymarketDataLoader").unwrap(),
                )
                .unwrap();
            globals
                .set_item("base_url", format!("http://{address}"))
                .unwrap();
            globals.set_item("expected_rate", expected_rate).unwrap();
            py.run(
                c_str!(
                    r#"
import asyncio
from decimal import Decimal

async def check_loader():
    loader = await PolymarketDataLoader.from_market_slug(
        "test-market", base_url_http=base_url, base_url_gamma=base_url,
        base_url_data_api=base_url,
    )
    assert loader.token_id == "101"
    schedule = loader.instrument.info["fee_schedule"]
    assert Decimal(str(schedule["rate"])) == Decimal(expected_rate)
    assert Decimal(str(schedule["exponent"])) == Decimal("1")
    assert schedule["takerOnly"] is True
    assert Decimal(str(schedule["rebateRate"])) == Decimal("0")
    return loader.instrument

instrument = asyncio.run(check_loader())
"#
                ),
                Some(&globals),
                None,
            )
            .unwrap();
            let instrument = globals.get_item("instrument").unwrap().unwrap();
            let model = module
                .getattr("PolymarketFeeModel")
                .unwrap()
                .call0()
                .unwrap();
            assert_python_fee_model_commissions(
                &model,
                &instrument,
                Decimal::ZERO,
                expected_taker_commission,
            );
        });

        server.abort();
        assert_eq!(asserted.load(Ordering::SeqCst), 0);
    }
}
