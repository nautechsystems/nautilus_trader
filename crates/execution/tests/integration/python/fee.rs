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

use nautilus_execution::{
    models::fee::{
        CappedOptionFeeModel, FeeModel, FeeModelAny, FixedFeeModel, MakerTakerFeeModel,
        PerContractFeeModel, ProbabilityPriceFeeModel, TieredNotionalOptionFeeModel,
    },
    python::fee::{
        PyFeeModel, fee_model_any_to_pyobject, pyobject_to_fee_model_any,
        pyobject_to_fee_model_handle,
    },
};
use nautilus_model::{
    enums::{LiquiditySide, OrderSide, OrderType},
    fees::MakerTakerFeeRates,
    instruments::{
        Instrument, InstrumentAny,
        stubs::{audusd_sim, binary_option, option_contract_appl},
    },
    orders::{Order, OrderAny, builder::OrderTestBuilder, stubs::TestOrderStubs},
    python::{instruments::instrument_any_to_pyobject, orders::order_any_to_pyobject},
    types::{Money, Price, Quantity},
};
use pyo3::{
    IntoPyObjectExt,
    exceptions::{PyRuntimeError, PyTypeError},
    ffi::c_str,
    prelude::*,
    types::PyDict,
};
use rstest::rstest;
use rust_decimal_macros::dec;

#[rstest]
fn test_python_fee_model_handle_calls_python_method() {
    Python::initialize();

    Python::attach(|py| {
        let expected_commission = Money::from("1.23 USD");
        let model = fee_model_with_commission(py, expected_commission);

        let handle = pyobject_to_fee_model_handle(&model).unwrap();
        let instrument = InstrumentAny::CurrencyPair(audusd_sim());
        let order = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from(100_000))
            .build();
        let commission = handle
            .get_commission(
                &order,
                Quantity::from(100_000),
                Price::from("0.80000"),
                &instrument,
                None,
            )
            .unwrap();

        assert_eq!(commission, expected_commission);
        assert_callback_args(&model, &order, &instrument);
    });
}

#[rstest]
fn test_python_fee_model_any_clones_and_retains_python_model() {
    Python::initialize();

    Python::attach(|py| {
        let expected_commission = Money::from("1.23 USD");
        let model = fee_model_with_commission(py, expected_commission);
        let fee_model = pyobject_to_fee_model_any(&model).unwrap();
        let cloned_fee_model = fee_model.clone();
        let original = fee_model_any_to_pyobject(py, &fee_model).unwrap();
        let retained = fee_model_any_to_pyobject(py, &cloned_fee_model).unwrap();
        let (instrument, order) = commission_inputs();
        let commission = cloned_fee_model
            .get_commission(
                &order,
                Quantity::from(100_000),
                Price::from("0.80000"),
                &instrument,
                None,
            )
            .unwrap();

        assert!(original.bind(py).is(&model));
        assert!(retained.bind(py).is(&model));
        assert_eq!(commission, expected_commission);
        assert_callback_args(&model, &order, &instrument);
    });
}

#[rstest]
fn test_python_fee_model_any_rejects_object_without_get_commission() {
    Python::initialize();

    Python::attach(|py| {
        let model = PyDict::new(py);
        let error = pyobject_to_fee_model_any(model.as_any()).unwrap_err();

        assert_eq!(
            error.to_string(),
            "TypeError: Cannot convert dict to FeeModel"
        );
    });
}

#[rstest]
fn test_python_fee_model_context_falls_back_to_get_commission() {
    Python::initialize();

    Python::attach(|py| {
        let expected_commission = Money::from("1.23 USD");
        let locals = PyDict::new(py);
        locals
            .set_item("FeeModel", py.get_type::<PyFeeModel>())
            .unwrap();
        let model = py
                .eval(
                    c_str!(
                        "type('CustomFeeModel', (FeeModel,), {\
                            'calls': [], \
                            'get_commission': \
                                lambda self, order, fill_quantity, fill_px, instrument: \
                                    self.calls.append((str(order.client_order_id), fill_quantity, fill_px, str(instrument.id))) or self.commission\
                        })()"
                    ),
                    None,
                    Some(&locals),
                )
                .unwrap();
        model
            .setattr("commission", expected_commission.into_py_any(py).unwrap())
            .unwrap();

        let handle = pyobject_to_fee_model_handle(&model).unwrap();
        let (instrument, order) = commission_inputs();
        let commission = handle
            .get_commission(
                &order,
                Quantity::from(100_000),
                Price::from("0.80000"),
                &instrument,
                Some(Price::from("0.70000")),
            )
            .unwrap();

        assert_eq!(commission, expected_commission);
        assert_callback_args(&model, &order, &instrument);
    });
}

#[rstest]
#[case::available(Some(Price::from("0.70000")))]
#[case::unavailable(None)]
fn test_python_fee_model_context_calls_python_override(#[case] underlying_px: Option<Price>) {
    Python::initialize();

    Python::attach(|py| {
        let expected_commission = Money::from("2.34 USD");
        let locals = PyDict::new(py);
        locals
            .set_item("FeeModel", py.get_type::<PyFeeModel>())
            .unwrap();
        let model = py
                .eval(
                    c_str!(
                        "type('CustomFeeModel', (FeeModel,), {\
                            'calls': [], \
                            'get_commission': \
                                lambda self, order, fill_quantity, fill_px, instrument: self.base_commission, \
                            'get_commission_with_context': \
                                lambda self, order, fill_quantity, fill_px, instrument, underlying_px=None: \
                                    self.calls.append((str(order.client_order_id), fill_quantity, fill_px, str(instrument.id), underlying_px)) or self.context_commission\
                        })()"
                    ),
                    None,
                    Some(&locals),
                )
                .unwrap();
        model
            .setattr(
                "base_commission",
                Money::from("1.23 USD").into_py_any(py).unwrap(),
            )
            .unwrap();
        model
            .setattr(
                "context_commission",
                expected_commission.into_py_any(py).unwrap(),
            )
            .unwrap();

        let handle = pyobject_to_fee_model_handle(&model).unwrap();
        let (instrument, order) = commission_inputs();
        let commission = handle
            .get_commission(
                &order,
                Quantity::from(100_000),
                Price::from("0.80000"),
                &instrument,
                underlying_px,
            )
            .unwrap();

        assert_eq!(commission, expected_commission);
        assert_context_callback_args(&model, &order, &instrument, underlying_px);
    });
}

#[rstest]
#[case("get_commission")]
#[case("get_commission_with_context")]
fn test_python_fee_model_propagates_callback_errors(#[case] method: &str) {
    Python::initialize();

    Python::attach(|py| {
        let locals = PyDict::new(py);
        locals
            .set_item("FeeModel", py.get_type::<PyFeeModel>())
            .unwrap();
        locals.set_item("method", method).unwrap();
        let model = py
            .eval(
                c_str!(
                    "type('CustomFeeModel', (FeeModel,), {\
                            method: lambda self, *args: \
                                (_ for _ in ()).throw(RuntimeError('boom'))\
                        })()"
                ),
                None,
                Some(&locals),
            )
            .unwrap();

        let handle = pyobject_to_fee_model_handle(&model).unwrap();
        let (instrument, order) = commission_inputs();
        let error = handle
            .get_commission(
                &order,
                Quantity::from(100_000),
                Price::from("0.80000"),
                &instrument,
                None,
            )
            .unwrap_err();

        assert_eq!(
            error.to_string(),
            format!("Python FeeModel.{method} failed: RuntimeError: boom")
        );
    });
}

#[rstest]
fn test_python_fee_model_preserves_override_lookup_error() {
    Python::initialize();

    Python::attach(|py| {
        let locals = PyDict::new(py);
        py.run(
            c_str!(
                r#"
class FeeMeta(type):
    @property
    def __mro__(cls):
        raise RuntimeError("lookup failed")

class CustomFeeModel(metaclass=FeeMeta):
    def get_commission(self, *args):
        raise AssertionError("unexpected callback")
"#
            ),
            None,
            Some(&locals),
        )
        .unwrap();
        let model = locals
            .get_item("CustomFeeModel")
            .unwrap()
            .unwrap()
            .call0()
            .unwrap();
        let handle = pyobject_to_fee_model_handle(&model).unwrap();
        let (instrument, order) = commission_inputs();
        let error = handle
            .get_commission(
                &order,
                Quantity::from(100_000),
                Price::from("0.80000"),
                &instrument,
                None,
            )
            .unwrap_err();

        assert_eq!(
            error.to_string(),
            "Python FeeModel.get_commission_with_context failed: RuntimeError: lookup failed"
        );
    });
}

#[rstest]
fn test_py_fee_model_get_commission_with_context_dispatches_and_maps_return_error() {
    Python::initialize();

    Python::attach(|py| {
        let expected_commission = Money::from("3.45 USD");
        let model = fee_model_with_commission(py, expected_commission);
        let (instrument, order) = commission_inputs();
        let py_order = order_any_to_pyobject(py, order.clone()).unwrap();
        let py_instrument = instrument_any_to_pyobject(py, instrument.clone()).unwrap();

        let result: Money = model
            .call_method1(
                "get_commission_with_context",
                (
                    py_order.bind(py),
                    Quantity::from(100_000),
                    Price::from("0.80000"),
                    py_instrument.bind(py),
                    Some(Price::from("0.70000")),
                ),
            )
            .unwrap()
            .extract()
            .unwrap();

        assert_eq!(result, expected_commission);
        assert_callback_args(&model, &order, &instrument);

        let locals = PyDict::new(py);
        locals
            .set_item("FeeModel", py.get_type::<PyFeeModel>())
            .unwrap();
        let bad_model = py
            .eval(
                c_str!(
                    "type('BadReturnFeeModel', (FeeModel,), {\
                        'get_commission': lambda self, *args: 'not-money'\
                    })()"
                ),
                None,
                Some(&locals),
            )
            .unwrap();
        let err = bad_model
            .call_method1(
                "get_commission_with_context",
                (
                    py_order.bind(py),
                    Quantity::from(100_000),
                    Price::from("0.80000"),
                    py_instrument.bind(py),
                ),
            )
            .unwrap_err();

        assert!(err.is_instance_of::<PyRuntimeError>(py));
    });
}

#[rstest]
fn test_builtin_fee_model_get_commission_validates_instrument_before_order() {
    Python::initialize();

    Python::attach(|py| {
        let model = FeeModelAny::Fixed(FixedFeeModel::new(Money::from("5.00 USD"), None).unwrap());
        let py_model = fee_model_any_to_pyobject(py, &model).unwrap();
        let (instrument, _) = commission_inputs();
        let py_instrument = instrument_any_to_pyobject(py, instrument).unwrap();

        let bad_instrument_err = py_model
            .bind(py)
            .call_method1(
                "get_commission",
                (
                    123_i64,
                    Quantity::from(1),
                    Price::from("1.00000"),
                    "not-an-instrument",
                ),
            )
            .unwrap_err();
        assert!(bad_instrument_err.is_instance_of::<PyTypeError>(py));
        assert_eq!(
            bad_instrument_err.value(py).to_string(),
            "`instrument` must be an `Instrument`, was `str`"
        );

        let bad_order_err = py_model
            .bind(py)
            .call_method1(
                "get_commission",
                (
                    123_i64,
                    Quantity::from(1),
                    Price::from("1.00000"),
                    py_instrument.bind(py),
                ),
            )
            .unwrap_err();
        assert!(bad_order_err.is_instance_of::<PyTypeError>(py));
        assert_eq!(
            bad_order_err.value(py).to_string(),
            "`order` must be an `Order`, was `int`"
        );
    });
}

#[rstest]
fn test_py_fee_model_get_commission_with_context_enforces_thread_affinity() {
    Python::initialize();

    let (model, order, instrument) = Python::attach(|py| {
        let model = fee_model_with_commission(py, Money::from("3.45 USD"));
        let (instrument, order) = commission_inputs();
        let py_order = order_any_to_pyobject(py, order).unwrap();
        let py_instrument = instrument_any_to_pyobject(py, instrument).unwrap();
        (model.unbind(), py_order, py_instrument)
    });

    let (model, panic_msg) = std::thread::spawn(move || {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            Python::attach(|py| {
                let _ = model.bind(py).call_method1(
                    "get_commission_with_context",
                    (
                        order.bind(py),
                        "invalid-fill-quantity",
                        Price::from("0.80000"),
                        instrument.bind(py),
                    ),
                );
            });
        }));

        let payload = result.expect_err("cross-thread call should fail unsendable check");
        let panic_msg = payload
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| payload.downcast_ref::<&str>().copied())
            .unwrap_or_default()
            .to_string();

        (model, panic_msg)
    })
    .join()
    .unwrap();

    Python::attach(|py| {
        let calls: Vec<(String, Quantity, Price, String)> =
            model.bind(py).getattr("calls").unwrap().extract().unwrap();
        assert!(
            panic_msg.contains("unsendable, but sent to another thread"),
            "unexpected panic: {panic_msg}"
        );
        assert!(calls.is_empty());
        drop(model);
    });
}

#[rstest]
#[case::fixed(
    FeeModelAny::Fixed(FixedFeeModel::new(Money::from("5.00 USD"), Some(false)).unwrap()),
    InstrumentAny::CurrencyPair(audusd_sim()),
    Quantity::from(100_000),
    Price::from("0.80000"),
    None,
    Money::from("5.00 USD")
)]
#[case::maker_taker(
    {
        let instrument = InstrumentAny::CurrencyPair(audusd_sim());
        let mut model = MakerTakerFeeModel::new(dec!(0.0001), dec!(0.0002));
        model.set_override(instrument.id(), MakerTakerFeeRates::new(dec!(0.0007), dec!(0.0011)));
        FeeModelAny::MakerTaker(model)
    },
    InstrumentAny::CurrencyPair(audusd_sim()),
    Quantity::from(100_000),
    Price::from("0.80000"),
    None,
    Money::from("56.00 USD")
)]
#[case::per_contract(
    FeeModelAny::PerContract(PerContractFeeModel::new(Money::from("1.25 USD")).unwrap()),
    InstrumentAny::CurrencyPair(audusd_sim()),
    Quantity::from(100),
    Price::from("0.80000"),
    None,
    Money::from("125.00 USD")
)]
#[case::probability_price(
    {
        let instrument = InstrumentAny::BinaryOption(binary_option());
        let mut model = ProbabilityPriceFeeModel::new(dec!(0.01), dec!(0.02));
        model.set_override(instrument.id(), MakerTakerFeeRates::new(dec!(0.04), dec!(0.05)));
        FeeModelAny::ProbabilityPrice(model)
    },
    InstrumentAny::BinaryOption(binary_option()),
    Quantity::from(100),
    Price::from("0.50"),
    None,
    Money::from_decimal(dec!(1.00), InstrumentAny::BinaryOption(binary_option()).quote_currency()).unwrap()
)]
#[case::capped_option(
    {
        let instrument = InstrumentAny::OptionContract(option_contract_appl());
        let mut model = CappedOptionFeeModel::new(dec!(0.0003), dec!(0.0004), Some(dec!(0.10))).unwrap();
        model.set_override(instrument.id(), MakerTakerFeeRates::new(dec!(0.002), dec!(0.003))).unwrap();
        FeeModelAny::CappedOption(model)
    },
    InstrumentAny::OptionContract(option_contract_appl()),
    Quantity::from(200),
    Price::from("1.00"),
    Some(Price::from("200.00")),
    Money::from("20.00 USD")
)]
#[case::tiered_notional_option(
    {
        let instrument = InstrumentAny::OptionContract(option_contract_appl());
        let mut model = TieredNotionalOptionFeeModel::new(dec!(0.0002), dec!(0.0005)).unwrap();
        model.set_override(instrument.id(), MakerTakerFeeRates::new(dec!(0.0007), dec!(0.0011))).unwrap();
        FeeModelAny::TieredNotionalOption(model)
    },
    InstrumentAny::OptionContract(option_contract_appl()),
    Quantity::from(200),
    Price::from("10.00"),
    None,
    Money::from("1.40 USD")
)]
fn test_builtin_fee_model_any_round_trip(
    #[case] model: FeeModelAny,
    #[case] instrument: InstrumentAny,
    #[case] fill_qty: Quantity,
    #[case] fill_px: Price,
    #[case] underlying_px: Option<Price>,
    #[case] expected_commission: Money,
) {
    Python::initialize();

    Python::attach(|py| {
        let py_model = fee_model_any_to_pyobject(py, &model).unwrap();
        assert!(py_model.bind(py).is_instance_of::<PyFeeModel>());

        let extracted = pyobject_to_fee_model_any(py_model.bind(py)).unwrap();
        assert_eq!(
            std::mem::discriminant(&extracted),
            std::mem::discriminant(&model)
        );
        assert_eq!(format!("{extracted:?}"), format!("{model:?}"));

        let limit_order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .price(fill_px)
            .quantity(fill_qty)
            .build();
        let filled_order =
            TestOrderStubs::make_filled_order(&limit_order, &instrument, LiquiditySide::Maker);
        let actual = extracted
            .get_commission(&filled_order, fill_qty, fill_px, &instrument, underlying_px)
            .unwrap();
        assert_eq!(actual, expected_commission);
    });
}

fn assert_callback_args(model: &Bound<'_, PyAny>, order: &OrderAny, instrument: &InstrumentAny) {
    let calls: Vec<(String, Quantity, Price, String)> =
        model.getattr("calls").unwrap().extract().unwrap();

    assert_eq!(
        calls,
        vec![(
            order.client_order_id().to_string(),
            Quantity::from(100_000),
            Price::from("0.80000"),
            instrument.id().to_string(),
        )]
    );
}

fn assert_context_callback_args(
    model: &Bound<'_, PyAny>,
    order: &OrderAny,
    instrument: &InstrumentAny,
    underlying_px: Option<Price>,
) {
    let calls: Vec<(String, Quantity, Price, String, Option<Price>)> =
        model.getattr("calls").unwrap().extract().unwrap();

    assert_eq!(
        calls,
        vec![(
            order.client_order_id().to_string(),
            Quantity::from(100_000),
            Price::from("0.80000"),
            instrument.id().to_string(),
            underlying_px,
        )]
    );
}

fn commission_inputs() -> (InstrumentAny, OrderAny) {
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();

    (instrument, order)
}

fn fee_model_with_commission(py: Python<'_>, commission: Money) -> Bound<'_, PyAny> {
    let locals = PyDict::new(py);
    locals
        .set_item("FeeModel", py.get_type::<PyFeeModel>())
        .unwrap();
    let model = py
            .eval(
                c_str!(
                    "type('CustomFeeModel', (FeeModel,), {\
                        'calls': [], \
                        'get_commission': \
                            lambda self, order, fill_quantity, fill_px, instrument: \
                                self.calls.append((str(order.client_order_id), fill_quantity, fill_px, str(instrument.id))) or self.commission\
                    })()"
                ),
                None,
                Some(&locals),
            )
            .unwrap();
    model
        .setattr("commission", commission.into_py_any(py).unwrap())
        .unwrap();

    model
}
