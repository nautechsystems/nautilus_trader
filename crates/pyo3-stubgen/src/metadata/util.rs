use std::{borrow::Cow, ffi::CString};

use pyo3::{prelude::*, types::*};

fn has_builtin_literal_repr(any: &Bound<'_, PyAny>) -> bool {
    if let Ok(float) = any.cast::<PyFloat>() {
        return float.value().is_finite();
    }

    if let Ok(complex) = any.cast::<PyComplex>() {
        return complex.real().is_finite() && complex.imag().is_finite();
    }

    if any.is_instance_of::<PyString>()
        || any.is_instance_of::<PyBool>()
        || any.is_instance_of::<PyInt>()
        || any.is_none()
    {
        return true;
    }

    if let Ok(dict) = any.cast::<PyDict>() {
        return dict
            .into_iter()
            .all(|(k, v)| has_builtin_literal_repr(&k) && has_builtin_literal_repr(&v));
    }

    if let Ok(list) = any.cast::<PyList>() {
        return list.into_iter().all(|v| has_builtin_literal_repr(&v));
    }

    if let Ok(tuple) = any.cast::<PyTuple>() {
        return tuple.into_iter().all(|v| has_builtin_literal_repr(&v));
    }

    false
}

/// whether eval(repr(any)) == any
pub fn valid_external_repr(any: &Bound<'_, PyAny>) -> Option<bool> {
    let globals = get_globals(any).ok()?;
    let fmt_str = any.repr().ok()?.to_string();
    let fmt_cstr = CString::new(fmt_str.clone()).ok()?;
    let new_any = any.py().eval(&fmt_cstr, Some(&globals), None).ok()?;
    new_any.eq(any).ok()
}

fn get_globals<'py>(any: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyDict>> {
    let type_object = any.get_type();
    let type_name = type_object.getattr("__name__")?;
    let type_name: Cow<str> = type_name.extract()?;
    let globals = PyDict::new(any.py());
    globals.set_item(type_name, type_object)?;
    Ok(globals)
}

/// Check if a PyFloat is a special value (inf, -inf, nan) and return its Python repr.
///
/// Python's `repr(float('inf'))` returns `"inf"`, which is not a self-contained
/// expression that can be evaluated without first defining or importing `inf`.
/// This function returns `float('inf')` style which works without imports.
fn try_special_float_repr(any: &Bound<'_, PyAny>) -> Option<String> {
    if !any.is_instance_of::<PyFloat>() {
        return None;
    }

    let value: f64 = any.extract().ok()?;
    if value.is_nan() {
        Some("float('nan')".to_string())
    } else if value.is_infinite() {
        if value.is_sign_positive() {
            Some("float('inf')".to_string())
        } else {
            Some("float('-inf')".to_string())
        }
    } else {
        None
    }
}

#[cfg_attr(not(feature = "infer_signature"), allow(unused_variables))]
pub fn fmt_py_obj<T: for<'py> pyo3::IntoPyObjectExt<'py>>(obj: T) -> String {
    #[cfg(feature = "infer_signature")]
    {
        fmt_py_parameter_default(obj)
    }

    #[cfg(not(feature = "infer_signature"))]
    {
        "...".to_owned()
    }
}

/// Render a typed Rust parameter default as a Python expression or `...`.
pub fn fmt_py_parameter_default<T: for<'py> pyo3::IntoPyObjectExt<'py>>(obj: T) -> String {
    pyo3::Python::initialize();
    pyo3::Python::attach(|py| {
        if let Ok(any) = obj.into_bound_py_any(py) {
            if let Some(special) = try_special_float_repr(&any) {
                return special;
            }

            if (has_builtin_literal_repr(&any)
                || valid_external_repr(&any).is_some_and(|valid| valid))
                && let Ok(py_str) = any.repr()
            {
                return py_str.to_string();
            }
        }

        "...".to_owned()
    })
}

#[cfg(all(test, feature = "infer_signature"))]
mod test {
    use super::*;

    #[pyclass]
    #[derive(Debug)]
    struct A {}

    #[test]
    fn test_fmt_dict() {
        pyo3::Python::initialize();
        pyo3::Python::attach(|py| {
            let dict = PyDict::new(py);
            _ = dict.set_item("k1", "v1");
            _ = dict.set_item("k2", 2);
            assert_eq!("{'k1': 'v1', 'k2': 2}", fmt_py_obj(dict.as_unbound()));
            // class A variable can not be formatted
            _ = dict.set_item("k3", A {});
            assert_eq!("...", fmt_py_obj(dict.as_unbound()));
        })
    }

    #[test]
    fn test_fmt_list() {
        pyo3::Python::initialize();
        pyo3::Python::attach(|py| {
            let list = PyList::new(py, [1, 2]).unwrap();
            assert_eq!("[1, 2]", fmt_py_obj(list.as_unbound()));
            // class A variable can not be formatted
            let list = PyList::new(py, [A {}, A {}]).unwrap();
            assert_eq!("...", fmt_py_obj(list.as_unbound()));
        })
    }

    #[test]
    fn test_fmt_tuple() {
        pyo3::Python::initialize();
        pyo3::Python::attach(|py| {
            let tuple = PyTuple::new(py, [1, 2]).unwrap();
            assert_eq!("(1, 2)", fmt_py_obj(tuple.as_unbound()));
            let tuple = PyTuple::new(py, [1]).unwrap();
            assert_eq!("(1,)", fmt_py_obj(tuple.as_unbound()));
            // class A variable can not be formatted
            let tuple = PyTuple::new(py, [A {}]).unwrap();
            assert_eq!("...", fmt_py_obj(tuple.as_unbound()));
        })
    }

    #[test]
    fn test_fmt_other() {
        // str
        assert_eq!("'123'", fmt_py_obj("123"));
        assert_eq!("\"don't\"", fmt_py_obj("don't"));
        assert_eq!("'str\\\\'", fmt_py_obj("str\\"));
        // bool
        assert_eq!("True", fmt_py_obj(true));
        assert_eq!("False", fmt_py_obj(false));
        // int
        assert_eq!("123", fmt_py_obj(123));
        // float
        assert_eq!("1.23", fmt_py_obj(1.23));
        // None
        let none: Option<usize> = None;
        assert_eq!("None", fmt_py_obj(none));
        // class A variable can not be formatted
        assert_eq!("...", fmt_py_obj(A {}));
    }

    #[test]
    fn test_fmt_special_float_values() {
        // Special float values should be converted to valid Python syntax
        assert_eq!("float('inf')", fmt_py_obj(f64::INFINITY));
        assert_eq!("float('-inf')", fmt_py_obj(f64::NEG_INFINITY));
        assert_eq!("float('nan')", fmt_py_obj(f64::NAN));
        // f32 special values should also work
        assert_eq!("float('inf')", fmt_py_obj(f32::INFINITY));
        assert_eq!("float('-inf')", fmt_py_obj(f32::NEG_INFINITY));
        assert_eq!("float('nan')", fmt_py_obj(f32::NAN));
    }

    #[test]
    fn test_fmt_enum() {
        #[pyclass(eq, eq_int, from_py_object)]
        #[derive(Clone, Debug, PartialEq, Eq, Hash)]
        pub enum Number {
            Float,
            Integer,
        }
        assert_eq!("Number.Float", fmt_py_obj(Number::Float));
    }
}

#[cfg(test)]
mod parameter_default_tests {
    use std::ffi::CStr;

    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case::positive_infinity(c"float('inf')", "float('inf')")]
    #[case::negative_infinity(c"float('-inf')", "float('-inf')")]
    #[case::nan(c"float('nan')", "float('nan')")]
    #[case::list(c"[float('inf')]", "...")]
    #[case::tuple(c"(float('-inf'),)", "...")]
    #[case::dict_value(c"{'limit': (float('nan'),)}", "...")]
    #[case::dict_key(c"{float('inf'): 1}", "...")]
    #[case::complex_real(c"complex(float('inf'), 0)", "...")]
    #[case::complex_imag(c"complex(0, float('nan'))", "...")]
    #[case::nested_complex(c"[complex(0, float('-inf'))]", "...")]
    #[case::finite(c"{'limit': [1.5, (2-3j)]}", "{'limit': [1.5, (2-3j)]}")]
    #[case::string(c"['nan', 'inf']", "['nan', 'inf']")]
    fn test_fmt_py_parameter_default(#[case] expression: &CStr, #[case] expected: &str) {
        Python::initialize();
        Python::attach(|py| {
            let value = py.eval(expression, None, None).unwrap();
            assert_eq!(fmt_py_parameter_default(value.as_unbound()), expected);
        });
    }
}
