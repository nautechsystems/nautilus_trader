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

use indexmap::IndexMap;
use nautilus_backtest::{
    config::{BacktestEngineConfig, SimulatedVenueConfig},
    engine::BacktestEngine,
    python::engine::PyBacktestEngine,
};
use nautilus_common::{
    actor::{DataActor, data_actor::ImportableActorConfig, registry::try_get_actor_unchecked},
    python::{
        actor::{PyDataActor, PyDataActorInner},
        wrappers::get_python_wrapper,
    },
};
use nautilus_core::UnixNanos;
use nautilus_execution::{
    models::{
        fee::{FeeModelAny, MakerTakerFeeModel},
        fill::FillModel,
    },
    python::{
        fee::PyFeeModel,
        fill::{PyFillModel, pyobject_to_fill_model_handle},
    },
};
use nautilus_model::{
    accounts::AccountAny,
    data::{Bar, BarType, Data, stubs::quote_audusd},
    enums::{AccountType, BookType, OmsType},
    identifiers::{ActorId, ComponentId, ExecAlgorithmId, StrategyId, Venue},
    instruments::{
        InstrumentAny,
        stubs::{audusd_sim, crypto_perpetual_ethusdt},
    },
    types::{Money, Price, Quantity},
};
use nautilus_testkit::{cache::TestCacheDatabaseControl, components::StateActor};
use nautilus_trading::python::{algorithm::PyExecutionAlgorithm, strategy::PyStrategy};
use pyo3::{
    IntoPyObjectExt, Python,
    exceptions::PyRuntimeError,
    ffi::c_str,
    prelude::*,
    types::{PyAnyMethods, PyDict, PyDictMethods},
};
use rstest::rstest;

fn create_binance_engine() -> BacktestEngine {
    let mut engine = BacktestEngine::new(BacktestEngineConfig::default()).unwrap();
    let venue_config = SimulatedVenueConfig::builder()
        .venue(Venue::from("BINANCE"))
        .oms_type(OmsType::Netting)
        .account_type(AccountType::Margin)
        .book_type(BookType::L1_MBP)
        .starting_balances(vec![Money::from("1_000_000 USDT")])
        .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
        .build()
        .unwrap();
    engine.add_venue(venue_config).unwrap();
    engine
}

#[rstest]
#[case::tick("TICK")]
#[case::volume("VOLUME")]
#[case::value("VALUE")]
fn test_run_non_time_bar_raises_runtime_error(#[case] aggregation: &str) {
    Python::initialize();

    Python::attach(|py| {
        let py_engine = py
            .get_type::<PyBacktestEngine>()
            .call1((BacktestEngineConfig::default(),))
            .unwrap();
        let bar_type =
            BarType::from(format!("ETHUSDT-PERP.BINANCE-200-{aggregation}-LAST-EXTERNAL").as_str());

        {
            let mut engine = py_engine
                .extract::<PyRefMut<'_, PyBacktestEngine>>()
                .unwrap();
            let config = SimulatedVenueConfig::builder()
                .venue(Venue::from("BINANCE"))
                .oms_type(OmsType::Netting)
                .account_type(AccountType::Margin)
                .book_type(BookType::L1_MBP)
                .starting_balances(vec![Money::from("1_000_000 USDT")])
                .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
                .build()
                .unwrap();
            engine.inner_mut().add_venue(config).unwrap();
            let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
            engine.inner_mut().add_instrument(&instrument).unwrap();

            let bar = Bar::new(
                bar_type,
                Price::from("1500.00"),
                Price::from("1505.00"),
                Price::from("1490.00"),
                Price::from("1502.00"),
                Quantity::from("100.000"),
                1_000_000_000.into(),
                1_000_000_000.into(),
            );

            engine
                .inner_mut()
                .add_data(vec![Data::Bar(bar)], None, true, true)
                .unwrap();
        }

        let error = py_engine.call_method0("run").unwrap_err();
        py_engine.call_method0("dispose").unwrap();

        assert!(error.is_instance_of::<PyRuntimeError>(py));
        assert_eq!(
            error.to_string(),
            format!(
                "RuntimeError: Bar execution requires time-aggregated bars, received {bar_type}"
            )
        );
    });
}

#[rstest]
fn test_add_venue_accepts_python_defined_fee_fill_and_margin_models() {
    Python::initialize();

    Python::attach(|py| {
        let py_engine = py
            .get_type::<PyBacktestEngine>()
            .call1((BacktestEngineConfig::default(),))
            .unwrap();

        let locals = PyDict::new(py);
        locals
            .set_item("FeeModel", py.get_type::<PyFeeModel>())
            .unwrap();
        locals
            .set_item("FillModel", py.get_type::<PyFillModel>())
            .unwrap();

        let fill_model = py
            .eval(
                c_str!(
                    "type('CustomFillModel', (FillModel,), {\
                        'is_limit_filled': lambda self: True, \
                        'is_slipped': lambda self: False\
                    })()"
                ),
                None,
                Some(&locals),
            )
            .unwrap();
        let fee_model = py
            .eval(
                c_str!(
                    "type('CustomFeeModel', (FeeModel,), {\
                        'get_commission': \
                            lambda self, order, fill_quantity, fill_px, instrument: self.commission\
                    })()"
                ),
                None,
                Some(&locals),
            )
            .unwrap();
        fee_model
            .setattr("commission", Money::from("0 USD").into_py_any(py).unwrap())
            .unwrap();

        locals
            .set_item("initial", Money::from("123.45 USD"))
            .unwrap();
        locals
            .set_item("maintenance", Money::from("67.89 USD"))
            .unwrap();
        let margin_model = py
            .eval(
                c_str!(
                    "type('Margin', (), {\
                        'calculate_initial_margin': lambda self, *args: initial, \
                        'calculate_maintenance_margin': lambda self, *args: maintenance\
                    })()"
                ),
                Some(&locals),
                None,
            )
            .unwrap();

        let kwargs = PyDict::new(py);
        kwargs.set_item("fill_model", fill_model).unwrap();
        kwargs.set_item("fee_model", fee_model).unwrap();
        kwargs.set_item("margin_model", margin_model).unwrap();

        py_engine
            .call_method(
                "add_venue",
                (
                    Venue::from("SIM"),
                    OmsType::Netting,
                    AccountType::Margin,
                    vec![Money::from("1_000_000 USD")],
                ),
                Some(&kwargs),
            )
            .unwrap();

        let instrument = InstrumentAny::CurrencyPair(audusd_sim());

        {
            let mut engine = py_engine
                .extract::<PyRefMut<'_, PyBacktestEngine>>()
                .unwrap();
            engine.inner_mut().add_instrument(&instrument).unwrap();
            engine
                .inner_mut()
                .add_data(vec![Data::Quote(quote_audusd())], None, true, true)
                .unwrap();
        }

        py_engine.call_method0("run").unwrap();

        let engine = py_engine.extract::<PyRef<'_, PyBacktestEngine>>().unwrap();
        let account = engine
            .inner()
            .kernel()
            .cache
            .borrow()
            .account_for_venue(&Venue::from("SIM"))
            .unwrap()
            .clone();

        let AccountAny::Margin(account) = account else {
            panic!("expected margin account")
        };

        let quantity = Quantity::from(10000);
        let price = Price::from("0.81234");
        assert_eq!(
            account
                .calculate_initial_margin(&instrument, quantity, price, None)
                .unwrap(),
            Money::from("123.45 USD")
        );
        assert_eq!(
            account
                .calculate_maintenance_margin(&instrument, quantity, price, None)
                .unwrap(),
            Money::from("67.89 USD")
        );
        assert_eq!(engine.inner().list_venues(), vec![Venue::from("SIM")]);
    });
}

#[rstest]
fn test_end_continues_after_state_persistence_error() {
    Python::initialize();

    let actor_id = ActorId::from("PY-END-FAIL-SAVE-ACTOR");
    let (database, control) = TestCacheDatabaseControl::create();
    control.set_fail_update_actor(true);

    let config = BacktestEngineConfig {
        save_state: true,
        run_analysis: false,
        ..Default::default()
    };

    Python::attach(|py| {
        let py_engine = py.get_type::<PyBacktestEngine>().call1((config,)).unwrap();

        {
            let mut engine = py_engine
                .extract::<PyRefMut<'_, PyBacktestEngine>>()
                .unwrap();
            engine
                .inner_mut()
                .kernel_mut()
                .cache
                .borrow_mut()
                .set_database(Box::new(database));
            engine
                .inner_mut()
                .add_actor(StateActor::new(
                    actor_id,
                    control.clone(),
                    IndexMap::from([("state".to_string(), b"value".to_vec())]),
                ))
                .unwrap();
            engine.inner_mut().kernel_mut().start();
            engine.inner_mut().kernel_mut().start_trader().unwrap();
            engine.inner_mut().kernel_mut().stop_trader();
        }

        py_engine.call_method0("end").unwrap();
        py_engine.call_method0("dispose").unwrap();
    });

    assert_eq!(
        control.events(),
        vec![
            "actor.on_start",
            "actor.on_stop",
            "actor.on_save",
            "actor.update:PY-END-FAIL-SAVE-ACTOR",
            "database.close",
        ]
    );
}

#[rstest]
fn test_reset_rewinds_python_strategy_before_hook() {
    Python::initialize();

    Python::attach(|py| {
        let py_engine = py
            .get_type::<PyBacktestEngine>()
            .call1((BacktestEngineConfig::default(),))
            .unwrap();

        {
            let mut engine = py_engine
                .extract::<PyRefMut<'_, PyBacktestEngine>>()
                .unwrap();
            let venue_config = SimulatedVenueConfig::builder()
                .venue(Venue::from("BINANCE"))
                .oms_type(OmsType::Netting)
                .account_type(AccountType::Margin)
                .book_type(BookType::L1_MBP)
                .starting_balances(vec![Money::from("1_000_000 USDT")])
                .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
                .build()
                .unwrap();
            engine.inner_mut().add_venue(venue_config).unwrap();
        }

        let globals = PyDict::new(py);
        globals
            .set_item("Strategy", py.get_type::<PyStrategy>())
            .unwrap();
        py.run(
            c_str!(
                r"
class ResetStrategy(Strategy):
    def on_start(self):
        self.order_factory.generate_client_order_id()
        self.order_factory.generate_order_list_id()

    def on_reset(self):
        factory = self.order_factory
        self.counts_at_reset = (
            factory.get_client_order_id_count(),
            factory.get_order_list_id_count(),
        )
        factory.generate_client_order_id()

config = type('Config', (), {'strategy_id': 'RESET-PY-001'})()
instance = ResetStrategy(config)
"
            ),
            Some(&globals),
            None,
        )
        .unwrap();
        let instance = globals.get_item("instance").unwrap().unwrap();
        py_engine
            .call_method1("add_strategy", (&instance,))
            .unwrap();
        py_engine
            .call_method1("run", (Some(1_u64), Some(1_u64), None::<String>, false))
            .unwrap();
        py_engine.call_method0("reset").unwrap();

        let counts = instance
            .getattr("counts_at_reset")
            .unwrap()
            .extract::<(usize, usize)>()
            .unwrap();
        assert_eq!(counts, (0, 0));
        let factory = instance.getattr("order_factory").unwrap();
        let count = factory
            .call_method0("get_client_order_id_count")
            .unwrap()
            .extract::<usize>()
            .unwrap();
        assert_eq!(count, 1);
    });
}

#[rstest]
fn test_reset_preserves_custom_python_fill_model_state() {
    Python::initialize();
    let mut engine = create_binance_engine();

    Python::attach(|py| {
        let model = py
            .eval(
                c_str!(
                    r"type('CustomFillModel', (), {
                        'calls': [],
                        'is_limit_filled': lambda self: True,
                        'is_slipped': lambda self: self.calls.append('slip') or False,
                        'reset': lambda self: self.calls.clear(),
                    })()"
                ),
                None,
                None,
            )
            .unwrap();
        let mut handle = pyobject_to_fill_model_handle(&model).unwrap();
        engine.change_fill_model(Venue::from("BINANCE"), handle.clone());
        let start = Some(UnixNanos::new(1));
        engine.run(start, start, None, false).unwrap();
        assert!(!handle.is_slipped().unwrap());

        engine.reset().unwrap();
        assert!(!handle.is_slipped().unwrap());

        let calls = model
            .getattr("calls")
            .unwrap()
            .extract::<Vec<String>>()
            .unwrap();
        assert_eq!(calls, vec!["slip", "slip"]);
    });
}

#[rstest]
fn test_add_strategy_registers_python_instance() {
    Python::initialize();

    Python::attach(|py| {
        let py_engine = py
            .get_type::<PyBacktestEngine>()
            .call1((BacktestEngineConfig::default(),))
            .unwrap();
        let config = py
            .eval(
                c_str!("type('_Cfg', (), {'strategy_id': 'S-INSTANCE-001'})()"),
                None,
                None,
            )
            .unwrap();
        let instance = py
            .get_type::<PyStrategy>()
            .as_any()
            .call1((config,))
            .unwrap();

        py_engine
            .call_method1("add_strategy", (&instance,))
            .unwrap();

        let engine = py_engine.extract::<PyRef<'_, PyBacktestEngine>>().unwrap();
        assert!(
            engine
                .inner()
                .kernel()
                .trader
                .borrow()
                .strategy_ids()
                .contains(&StrategyId::from("S-INSTANCE-001"))
        );
    });
}

#[rstest]
fn test_add_actor_registers_python_instance() {
    Python::initialize();

    Python::attach(|py| {
        let py_engine = py
            .get_type::<PyBacktestEngine>()
            .call1((BacktestEngineConfig::default(),))
            .unwrap();
        let config = py
            .eval(
                c_str!("type('_Cfg', (), {'actor_id': 'A-INSTANCE-001'})()"),
                None,
                None,
            )
            .unwrap();
        let instance = py
            .get_type::<PyDataActor>()
            .as_any()
            .call1((config,))
            .unwrap();

        py_engine.call_method1("add_actor", (&instance,)).unwrap();

        let engine = py_engine.extract::<PyRef<'_, PyBacktestEngine>>().unwrap();
        assert!(
            engine
                .inner()
                .kernel()
                .trader
                .borrow()
                .actor_ids()
                .contains(&ActorId::from("A-INSTANCE-001"))
        );
    });
}

#[rstest]
#[case::no_separator("actors")]
#[case::empty_module(":Actor")]
#[case::empty_class("actors:")]
#[case::extra_separator("actors:Actor:Extra")]
fn test_add_actor_from_config_rejects_malformed_path(#[case] actor_path: &str) {
    Python::initialize();

    Python::attach(|py| {
        let py_engine = py
            .get_type::<PyBacktestEngine>()
            .call1((BacktestEngineConfig::default(),))
            .unwrap();
        let config = py
            .get_type::<ImportableActorConfig>()
            .call1((actor_path, "", PyDict::new(py)))
            .unwrap();

        let error = py_engine
            .call_method1("add_actor_from_config", (config,))
            .unwrap_err();

        assert_eq!(
            error.to_string(),
            "ValueError: actor_path must be in format 'module.path:ClassName'"
        );
    });
}

#[rstest]
#[case::sets_attributes("AttributeConfig", Ok("A-IMPORT-001-POST"))]
#[case::rejects_both(
    "RejectingConfig",
    Err(
        "RuntimeError: Failed to create config instance. \
         Tried kwargs: ValueError: rejected ['actor_id'], default: ValueError: rejected []"
    )
)]
fn test_add_actor_from_config_falls_back_to_default_config(
    #[case] config_class: &str,
    #[case] expected: Result<&str, &str>,
) {
    Python::initialize();

    Python::attach(|py| {
        let module = PyModule::from_code(
            py,
            c_str!(
                "
class AttributeConfig:
    def __init__(self):
        self.actor_id = None

    def __post_init__(self):
        self.actor_id = f'{self.actor_id}-POST'


class RejectingConfig:
    def __init__(self, **kwargs):
        raise ValueError(f'rejected {sorted(kwargs)}')
"
            ),
            c_str!("importable_actor_configs.py"),
            c_str!("importable_actor_configs"),
        )
        .unwrap();
        module.add("Actor", py.get_type::<PyDataActor>()).unwrap();
        let py_engine = py
            .get_type::<PyBacktestEngine>()
            .call1((BacktestEngineConfig::default(),))
            .unwrap();
        let fields = PyDict::new(py);
        fields.set_item("actor_id", "A-IMPORT-001").unwrap();
        let config = py
            .get_type::<ImportableActorConfig>()
            .call1((
                "importable_actor_configs:Actor",
                format!("importable_actor_configs:{config_class}"),
                fields,
            ))
            .unwrap();

        let result = py_engine
            .call_method1("add_actor_from_config", (config,))
            .map_err(|e| e.to_string());

        let engine = py_engine.extract::<PyRef<'_, PyBacktestEngine>>().unwrap();
        let actor_ids = engine.inner().kernel().trader.borrow().actor_ids();
        let actual = result.map(|_| actor_ids);
        assert_eq!(
            actual,
            expected
                .map(|id| vec![ActorId::from(id)])
                .map_err(ToString::to_string)
        );
    });
}

#[rstest]
#[case::string("string", Some("EXEC-CONFIG"))]
#[case::exec_id("exec_id", Some("EXEC-CONFIG"))]
#[case::actor_id("actor_id", Some("EXEC-CONFIG"))]
#[case::fallback("fallback", Some("ACTOR-FALLBACK"))]
#[case::invalid("invalid", None)]
fn test_add_exec_algorithm_registers_python_instance(
    #[case] id_type: &str,
    #[case] expected_id: Option<&str>,
) {
    Python::initialize();

    Python::attach(|py| {
        let py_engine = py
            .get_type::<PyBacktestEngine>()
            .call1((BacktestEngineConfig::default(),))
            .unwrap();
        let attributes = PyDict::new(py);
        attributes.set_item("actor_id", "ACTOR-FALLBACK").unwrap();
        attributes.set_item("log_events", false).unwrap();
        attributes.set_item("log_commands", true).unwrap();

        let id = match id_type {
            "string" => Some("EXEC-CONFIG".into_py_any(py).unwrap()),
            "exec_id" => Some(
                ExecAlgorithmId::from("EXEC-CONFIG")
                    .into_py_any(py)
                    .unwrap(),
            ),
            "actor_id" => Some(ActorId::from("EXEC-CONFIG").into_py_any(py).unwrap()),
            "invalid" => Some(42.into_py_any(py).unwrap()),
            "fallback" => None,
            _ => unreachable!(),
        };

        if let Some(id) = id {
            attributes.set_item("exec_algorithm_id", id).unwrap();
        }

        let config = py
            .import("types")
            .unwrap()
            .getattr("SimpleNamespace")
            .unwrap()
            .call((), Some(&attributes))
            .unwrap();
        let instance = py.get_type::<PyDataActor>().call0().unwrap();

        {
            let mut actor = instance.extract::<PyRefMut<'_, PyDataActor>>().unwrap();
            actor.set_config(Some(config.unbind())).unwrap();
            actor.set_log_events(true).unwrap();
            actor.set_log_commands(false).unwrap();
        }

        let result = py_engine.call_method1("add_exec_algorithm", (&instance,));
        let engine = py_engine.extract::<PyRef<'_, PyBacktestEngine>>().unwrap();

        if let Some(expected_id) = expected_id {
            result.unwrap();
            let actor = try_get_actor_unchecked::<PyDataActorInner>(&expected_id.into()).unwrap();
            let config = DataActor::config(&*actor);
            assert_eq!(
                engine.inner().kernel().trader.borrow().exec_algorithm_ids(),
                vec![ExecAlgorithmId::from(expected_id)]
            );
            assert_eq!((config.log_events, config.log_commands), (false, true));
        } else {
            assert_eq!(
                result.unwrap_err().to_string(),
                "RuntimeError: Invalid `exec_algorithm_id`/`actor_id` type"
            );
            assert_eq!(
                engine.inner().kernel().trader.borrow().exec_algorithm_ids(),
                Vec::new()
            );
        }
    });
}

#[rstest]
fn test_add_exec_algorithm_retains_py_execution_algorithm_wrapper() {
    Python::initialize();

    Python::attach(|py| {
        let py_engine = py
            .get_type::<PyBacktestEngine>()
            .call1((BacktestEngineConfig::default(),))
            .unwrap();
        let config = py
            .eval(
                c_str!("type('_Cfg', (), {'exec_algorithm_id': 'EXEC-WRAPPED-001'})()"),
                None,
                None,
            )
            .unwrap();
        let instance = py
            .get_type::<PyExecutionAlgorithm>()
            .as_any()
            .call1((config,))
            .unwrap();

        py_engine
            .call_method1("add_exec_algorithm", (&instance,))
            .unwrap();

        let engine = py_engine.extract::<PyRef<'_, PyBacktestEngine>>().unwrap();
        assert!(
            engine
                .inner()
                .kernel()
                .trader
                .borrow()
                .exec_algorithm_ids()
                .contains(&ExecAlgorithmId::from("EXEC-WRAPPED-001"))
        );
        assert!(
            get_python_wrapper(ComponentId::from("EXEC-WRAPPED-001"))
                .expect("registering must retain the algorithm's Python wrapper")
                .bind(py)
                .is(&instance)
        );
    });
}

#[rstest]
fn test_add_exec_algorithm_colliding_with_actor_leaves_the_actor_registered() {
    Python::initialize();

    Python::attach(|py| {
        let py_engine = py
            .get_type::<PyBacktestEngine>()
            .call1((BacktestEngineConfig::default(),))
            .unwrap();
        let actor_config = py
            .eval(
                c_str!("type('_Cfg', (), {'actor_id': 'COLLIDING-ALGO'})()"),
                None,
                None,
            )
            .unwrap();
        let actor = py
            .get_type::<PyDataActor>()
            .as_any()
            .call1((actor_config,))
            .unwrap();

        py_engine.call_method1("add_actor", (&actor,)).unwrap();

        let algorithm_config = py
            .eval(
                c_str!("type('_Cfg', (), {'exec_algorithm_id': 'COLLIDING-ALGO'})()"),
                None,
                None,
            )
            .unwrap();
        let algorithm = py
            .get_type::<PyExecutionAlgorithm>()
            .as_any()
            .call1((algorithm_config,))
            .unwrap();

        let error = py_engine
            .call_method1("add_exec_algorithm", (&algorithm,))
            .expect_err("an algorithm colliding with a live actor must not register");
        assert!(error.to_string().contains("already registered"));

        let engine = py_engine.extract::<PyRef<'_, PyBacktestEngine>>().unwrap();
        assert_eq!(
            engine.inner().kernel().trader.borrow().actor_ids(),
            vec![ActorId::from("COLLIDING-ALGO")]
        );
        assert!(
            engine
                .inner()
                .kernel()
                .trader
                .borrow()
                .exec_algorithm_ids()
                .is_empty()
        );
        assert!(
            get_python_wrapper(ComponentId::from("COLLIDING-ALGO"))
                .expect("the actor must still hold its wrapper")
                .bind(py)
                .is(&actor)
        );
    });
}

#[rstest]
fn test_add_strategies_registers_multiple_python_instances() {
    Python::initialize();

    Python::attach(|py| {
        let py_engine = py
            .get_type::<PyBacktestEngine>()
            .call1((BacktestEngineConfig::default(),))
            .unwrap();
        let strategy_type = py.get_type::<PyStrategy>();
        let first_config = py
            .eval(
                c_str!("type('_Cfg', (), {'strategy_id': 'S-MULTI-001'})()"),
                None,
                None,
            )
            .unwrap();
        let second_config = py
            .eval(
                c_str!("type('_Cfg', (), {'strategy_id': 'S-MULTI-002'})()"),
                None,
                None,
            )
            .unwrap();
        let instances = vec![
            strategy_type
                .as_any()
                .call1((first_config,))
                .unwrap()
                .unbind(),
            strategy_type
                .as_any()
                .call1((second_config,))
                .unwrap()
                .unbind(),
        ];

        py_engine
            .call_method1("add_strategies", (instances,))
            .unwrap();

        let engine = py_engine.extract::<PyRef<'_, PyBacktestEngine>>().unwrap();
        let trader = engine.inner().kernel().trader.borrow();
        let strategy_ids = trader.strategy_ids();
        assert!(strategy_ids.contains(&StrategyId::from("S-MULTI-001")));
        assert!(strategy_ids.contains(&StrategyId::from("S-MULTI-002")));
    });
}

#[rstest]
fn test_add_exec_algorithms_registers_multiple_python_instances() {
    Python::initialize();

    Python::attach(|py| {
        let py_engine = py
            .get_type::<PyBacktestEngine>()
            .call1((BacktestEngineConfig::default(),))
            .unwrap();
        let algo_type = py.get_type::<PyDataActor>();
        let first_config = py
            .eval(
                c_str!("type('_Cfg', (), {'exec_algorithm_id': 'EXEC-MULTI-001'})()"),
                None,
                None,
            )
            .unwrap();
        let second_config = py
            .eval(
                c_str!("type('_Cfg', (), {'exec_algorithm_id': 'EXEC-MULTI-002'})()"),
                None,
                None,
            )
            .unwrap();
        let instances = vec![
            algo_type.as_any().call1((first_config,)).unwrap().unbind(),
            algo_type.as_any().call1((second_config,)).unwrap().unbind(),
        ];

        py_engine
            .call_method1("add_exec_algorithms", (instances,))
            .unwrap();

        let engine = py_engine.extract::<PyRef<'_, PyBacktestEngine>>().unwrap();
        let trader = engine.inner().kernel().trader.borrow();
        let exec_algorithm_ids = trader.exec_algorithm_ids();
        assert!(exec_algorithm_ids.contains(&ExecAlgorithmId::from("EXEC-MULTI-001")));
        assert!(exec_algorithm_ids.contains(&ExecAlgorithmId::from("EXEC-MULTI-002")));
    });
}
