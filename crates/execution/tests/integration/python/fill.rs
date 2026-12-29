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

use nautilus_core::UnixNanos;
use nautilus_execution::{
    models::fill::{FillModel, FillModelHandle},
    python::fill::{
        fill_model_any_to_pyobject, pyobject_to_fill_model_any, pyobject_to_fill_model_handle,
    },
};
use nautilus_model::{
    data::order::BookOrder,
    enums::{BookType, OrderSide, OrderType},
    instruments::{Instrument, InstrumentAny, stubs::audusd_sim},
    orderbook::OrderBook,
    orders::builder::OrderTestBuilder,
    types::{Price, Quantity},
};
use pyo3::{exceptions::PyTypeError, ffi::c_str, prelude::*};
use rstest::rstest;

#[rstest]
fn test_python_fill_model_any_clones_preserve_instance_and_state() {
    Python::initialize();

    Python::attach(|py| {
        let model = py
            .eval(
                c_str!(
                    "type('CustomFillModel', (), {\
                        'calls': [], \
                        'is_limit_filled': lambda self: self.calls.append('limit') or False, \
                        'is_slipped': lambda self: self.calls.append('slip') or True, \
                        'fill_limit_inside_spread': lambda self: True\
                    })()"
                ),
                None,
                None,
            )
            .unwrap();
        let first = pyobject_to_fill_model_any(&model).unwrap();
        let second = first.clone();
        let returned = fill_model_any_to_pyobject(py, &second).unwrap();
        let mut first: FillModelHandle = first.into();
        let mut second: FillModelHandle = second.into();

        assert!(!first.is_limit_filled().unwrap());
        assert!(second.is_slipped().unwrap());
        assert!(second.fill_limit_inside_spread().unwrap());
        assert!(returned.bind(py).is(&model));
        assert_eq!(
            model
                .getattr("calls")
                .unwrap()
                .extract::<Vec<String>>()
                .unwrap(),
            vec!["limit", "slip"],
        );
    });
}

#[rstest]
fn test_python_fill_model_handle_calls_python_methods() {
    Python::initialize();

    Python::attach(|py| {
        let model = py
            .eval(
                c_str!(
                    "type('CustomFillModel', (), {\
                        'is_limit_filled': lambda self: False, \
                        'is_slipped': lambda self: True, \
                        'fill_limit_inside_spread': lambda self: True\
                    })()"
                ),
                None,
                None,
            )
            .unwrap();
        let mut handle = pyobject_to_fill_model_handle(&model).unwrap();

        assert!(!handle.is_limit_filled().unwrap());
        assert!(handle.is_slipped().unwrap());
        assert!(handle.fill_limit_inside_spread().unwrap());
    });
}

#[rstest]
#[case::neither(&[])]
#[case::limit_only(&["is_limit_filled"])]
#[case::slipped_only(&["is_slipped"])]
fn test_python_fill_model_any_rejects_missing_required_methods(#[case] methods: &[&str]) {
    Python::initialize();

    Python::attach(|py| {
        let model = py
            .eval(c_str!("type('CustomFillModel', (), {})()"), None, None)
            .unwrap();
        let callback = py.eval(c_str!("lambda self: True"), None, None).unwrap();
        for method in methods {
            model.setattr(*method, &callback).unwrap();
        }

        let error = pyobject_to_fill_model_any(&model).unwrap_err();

        assert!(error.is_instance_of::<PyTypeError>(py));
        assert_eq!(
            error.to_string(),
            "TypeError: Cannot convert CustomFillModel to FillModel"
        );
    });
}

#[rstest]
fn test_python_fill_model_handle_calls_python_liquidity_method(
    #[values(None, Some(Price::from("0.80000")))] best_bid: Option<Price>,
    #[values(None, Some(Price::from("0.80010")))] best_ask: Option<Price>,
    #[values(false, true)] returns_book: bool,
) {
    Python::initialize();

    Python::attach(|py| {
        let instrument = InstrumentAny::CurrencyPair(audusd_sim());
        let order = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from(100_000))
            .build();
        let model = py
            .eval(
                c_str!(
                    "type('CustomFillModel', (), {\
                        'is_limit_filled': lambda self: True, \
                        'is_slipped': lambda self: False, \
                        'quotes': [], \
                        'get_orderbook_for_fill_simulation': \
                            lambda self, instrument, order, best_bid, best_ask: \
                                self.quotes.append((best_bid, best_ask)) or self.book\
                    })()"
                ),
                None,
                None,
            )
            .unwrap();
        let mut expected = OrderBook::new(instrument.id(), BookType::L2_MBP);
        expected.add(
            BookOrder::new(
                OrderSide::Buy,
                Price::from("0.71234"),
                Quantity::from(12),
                17,
            ),
            0,
            23,
            UnixNanos::from(29),
        );
        model
            .setattr(
                "book",
                if returns_book {
                    Some(Py::new(py, expected.clone()).unwrap())
                } else {
                    None
                },
            )
            .unwrap();

        let mut handle = pyobject_to_fill_model_handle(&model).unwrap();

        let book = handle
            .get_orderbook_for_fill_simulation(&instrument, &order, best_bid, best_ask)
            .unwrap();

        if returns_book {
            let book = book.unwrap();
            assert_eq!(book.instrument_id, expected.instrument_id);
            assert_eq!(book.book_type, expected.book_type);
            assert_eq!(book.sequence, 23);
            assert_eq!(book.ts_last, UnixNanos::from(29));
            assert_eq!(book.update_count, 1);
            assert_eq!(book.bids_as_map(None), expected.bids_as_map(None));
            assert_eq!(book.asks_as_map(None), expected.asks_as_map(None));
        } else {
            assert!(book.is_none());
        }

        let quotes: Vec<(Option<Price>, Option<Price>)> =
            model.getattr("quotes").unwrap().extract().unwrap();
        assert_eq!(quotes, vec![(best_bid, best_ask)]);
    });
}

#[rstest]
fn test_python_fill_model_handle_uses_defaults_for_missing_optional_methods() {
    Python::initialize();

    Python::attach(|py| {
        let instrument = InstrumentAny::CurrencyPair(audusd_sim());
        let order = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from(100_000))
            .build();
        let model = py
            .eval(
                c_str!(
                    "type('CustomFillModel', (), {\
                        'is_limit_filled': lambda self: True, \
                        'is_slipped': lambda self: False\
                    })()"
                ),
                None,
                None,
            )
            .unwrap();
        let mut handle = pyobject_to_fill_model_handle(&model).unwrap();

        let book = handle
            .get_orderbook_for_fill_simulation(
                &instrument,
                &order,
                Some(Price::from("0.80000")),
                Some(Price::from("0.80010")),
            )
            .unwrap();

        assert!(!handle.fill_limit_inside_spread().unwrap());
        assert!(book.is_none());
    });
}

#[rstest]
#[case("is_limit_filled")]
#[case("is_slipped")]
#[case("fill_limit_inside_spread")]
#[case("get_orderbook_for_fill_simulation")]
fn test_python_fill_model_any_propagates_callback_errors(#[case] method: &str) {
    Python::initialize();

    Python::attach(|py| {
        let model = py
            .eval(
                c_str!(
                    "type('CustomFillModel', (), {\
                        'is_limit_filled': lambda self: True, \
                        'is_slipped': lambda self: False\
                    })()"
                ),
                None,
                None,
            )
            .unwrap();
        let callback = py
            .eval(
                c_str!("lambda *args: (_ for _ in ()).throw(ValueError('boom'))"),
                None,
                None,
            )
            .unwrap();
        model.setattr(method, callback).unwrap();
        let mut model = pyobject_to_fill_model_any(&model).unwrap();
        let error = match method {
            "is_limit_filled" => model.is_limit_filled().unwrap_err(),
            "is_slipped" => model.is_slipped().unwrap_err(),
            "fill_limit_inside_spread" => model.fill_limit_inside_spread().unwrap_err(),
            "get_orderbook_for_fill_simulation" => {
                let instrument = InstrumentAny::CurrencyPair(audusd_sim());
                let order = OrderTestBuilder::new(OrderType::Market)
                    .instrument_id(instrument.id())
                    .side(OrderSide::Buy)
                    .quantity(Quantity::from(100_000))
                    .build();
                model
                    .get_orderbook_for_fill_simulation(&instrument, &order, None, None)
                    .unwrap_err()
            }
            _ => unreachable!(),
        };

        assert_eq!(
            error.to_string(),
            format!("Python FillModel.{method} failed: ValueError: boom")
        );
    });
}

#[rstest]
fn test_python_fill_model_handle_propagates_python_error() {
    Python::initialize();

    Python::attach(|py| {
        let model = py
            .eval(
                c_str!(
                    "type('CustomFillModel', (), {\
                        'is_limit_filled': lambda self: \
                            (_ for _ in ()).throw(RuntimeError('boom')), \
                        'is_slipped': lambda self: False\
                    })()"
                ),
                None,
                None,
            )
            .unwrap();
        let mut handle = pyobject_to_fill_model_handle(&model).unwrap();
        let error = handle.is_limit_filled().unwrap_err().to_string();

        assert!(error.contains("Python FillModel.is_limit_filled failed"));
        assert!(error.contains("boom"));
    });
}
