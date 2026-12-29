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

use nautilus_execution::{
    models::fee::FeeModel,
    python::fee::{
        PyFeeModel, fee_model_any_to_pyobject, pyobject_to_fee_model_any,
        pyobject_to_fee_model_handle,
    },
};
use nautilus_model::{
    enums::{OrderSide, OrderType},
    instruments::{Instrument, InstrumentAny, stubs::audusd_sim},
    orders::{Order, OrderAny, builder::OrderTestBuilder},
    types::{Money, Price, Quantity},
};
use pyo3::{IntoPyObjectExt, ffi::c_str, prelude::*, types::PyDict};
use rstest::rstest;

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
