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

use std::{
    collections::hash_map::DefaultHasher,
    hash::{Hash, Hasher},
    str::FromStr,
};

use nautilus_core::python::{
    correctness_error_to_pyvalue_err, get_pytype_name, to_pytype_err, to_pyvalue_err,
};
use pyo3::{IntoPyObjectExt, basic::CompareOp, prelude::*, types::PyFloat};
use rust_decimal::{Decimal, RoundingStrategy};

use super::fixed::{
    ArithmeticError, ArithmeticOperation, FloatArithmetic, check_raw_scales,
    extract_arithmetic_decimal,
};
use crate::types::{Currency, Money, fixed::raw_scale, money::MoneyRaw};

#[pyo3_stub_gen::derive::gen_stub_pymethods]
#[pymethods]
impl Money {
    /// Represents an amount of money in a specified currency denomination.
    ///
    /// The currency precision supplies default rounding and minimum display precision.
    /// Exact constructors and raw construction retain finer native fixed-point amounts.
    ///
    /// - `MONEY_MAX` - Maximum representable money amount
    /// - `MONEY_MIN` - Minimum representable money amount
    #[new]
    fn py_new(amount: f64, currency: Currency) -> PyResult<Self> {
        Self::new_checked(amount, currency).map_err(to_pyvalue_err)
    }

    fn __reduce__(&self, py: Python) -> PyResult<Py<PyAny>> {
        let from_raw = py.get_type::<Self>().getattr("from_raw")?;
        let args = (self.raw(), self.currency).into_py_any(py)?;
        (from_raw, args).into_py_any(py)
    }

    fn __richcmp__(
        &self,
        other: &Bound<'_, PyAny>,
        op: CompareOp,
        py: Python<'_>,
    ) -> PyResult<Py<PyAny>> {
        if let Ok(other_money) = other.extract::<Self>() {
            if self.currency != other_money.currency {
                return Err(to_pyvalue_err(format!(
                    "Cannot compare Money with different currencies: {} vs {}",
                    self.currency.code, other_money.currency.code
                )));
            }

            let result = match op {
                CompareOp::Eq => self.eq(&other_money),
                CompareOp::Ne => self.ne(&other_money),
                CompareOp::Ge => self.ge(&other_money),
                CompareOp::Gt => self.gt(&other_money),
                CompareOp::Le => self.le(&other_money),
                CompareOp::Lt => self.lt(&other_money),
            };

            result.into_py_any(py)
        } else {
            Ok(py.NotImplemented())
        }
    }

    fn __hash__(&self) -> isize {
        let mut h = DefaultHasher::new();
        self.hash(&mut h);
        h.finish() as isize
    }

    fn __add__(&self, other: &Bound<'_, PyAny>, py: Python) -> PyResult<Py<PyAny>> {
        if other.is_instance_of::<PyFloat>() {
            let other_float: f64 = other.extract::<f64>()?;
            ArithmeticOperation::Add
                .checked_f64(self.as_f64_checked()?, other_float)?
                .into_py_any(py)
        } else if let Ok(other_money) = other.extract::<Self>() {
            check_money_currency(self, &other_money)?;
            check_raw_scales(self.currency.precision, other_money.currency.precision)?;
            (*self)
                .checked_add(other_money)
                .ok_or(ArithmeticError::Overflow)?
                .into_py_any(py)
        } else if let Some(other_dec) = extract_arithmetic_decimal(other) {
            ArithmeticOperation::Add
                .checked_decimal(self.as_decimal(), other_dec)?
                .into_py_any(py)
        } else {
            let pytype_name = get_pytype_name(other)?;
            Err(to_pytype_err(format!(
                "Unsupported type for __add__, was `{pytype_name}`"
            )))
        }
    }

    fn __radd__(&self, other: &Bound<'_, PyAny>, py: Python) -> PyResult<Py<PyAny>> {
        if other.is_instance_of::<PyFloat>() {
            let other_float: f64 = other.extract()?;
            ArithmeticOperation::Add
                .checked_f64(other_float, self.as_f64_checked()?)?
                .into_py_any(py)
        } else if let Ok(other_money) = other.extract::<Self>() {
            check_money_currency(&other_money, self)?;
            check_raw_scales(other_money.currency.precision, self.currency.precision)?;
            other_money
                .checked_add(*self)
                .ok_or(ArithmeticError::Overflow)?
                .into_py_any(py)
        } else if let Some(other_dec) = extract_arithmetic_decimal(other) {
            ArithmeticOperation::Add
                .checked_decimal(other_dec, self.as_decimal())?
                .into_py_any(py)
        } else {
            let pytype_name = get_pytype_name(other)?;
            Err(to_pytype_err(format!(
                "Unsupported type for __radd__, was `{pytype_name}`"
            )))
        }
    }

    fn __sub__(&self, other: &Bound<'_, PyAny>, py: Python) -> PyResult<Py<PyAny>> {
        if other.is_instance_of::<PyFloat>() {
            let other_float: f64 = other.extract()?;
            ArithmeticOperation::Sub
                .checked_f64(self.as_f64_checked()?, other_float)?
                .into_py_any(py)
        } else if let Ok(other_money) = other.extract::<Self>() {
            check_money_currency(self, &other_money)?;
            check_raw_scales(self.currency.precision, other_money.currency.precision)?;
            (*self)
                .checked_sub(other_money)
                .ok_or(ArithmeticError::Overflow)?
                .into_py_any(py)
        } else if let Some(other_dec) = extract_arithmetic_decimal(other) {
            ArithmeticOperation::Sub
                .checked_decimal(self.as_decimal(), other_dec)?
                .into_py_any(py)
        } else {
            let pytype_name = get_pytype_name(other)?;
            Err(to_pytype_err(format!(
                "Unsupported type for __sub__, was `{pytype_name}`"
            )))
        }
    }

    fn __rsub__(&self, other: &Bound<'_, PyAny>, py: Python) -> PyResult<Py<PyAny>> {
        if other.is_instance_of::<PyFloat>() {
            let other_float: f64 = other.extract()?;
            ArithmeticOperation::Sub
                .checked_f64(other_float, self.as_f64_checked()?)?
                .into_py_any(py)
        } else if let Ok(other_money) = other.extract::<Self>() {
            check_money_currency(&other_money, self)?;
            check_raw_scales(other_money.currency.precision, self.currency.precision)?;
            other_money
                .checked_sub(*self)
                .ok_or(ArithmeticError::Overflow)?
                .into_py_any(py)
        } else if let Some(other_dec) = extract_arithmetic_decimal(other) {
            ArithmeticOperation::Sub
                .checked_decimal(other_dec, self.as_decimal())?
                .into_py_any(py)
        } else {
            let pytype_name = get_pytype_name(other)?;
            Err(to_pytype_err(format!(
                "Unsupported type for __rsub__, was `{pytype_name}`"
            )))
        }
    }

    fn __mul__(&self, other: &Bound<'_, PyAny>, py: Python) -> PyResult<Py<PyAny>> {
        if other.is_instance_of::<PyFloat>() {
            let other_float: f64 = other.extract()?;
            ArithmeticOperation::Mul
                .checked_f64(self.as_f64_checked()?, other_float)?
                .into_py_any(py)
        } else if let Ok(other_money) = other.extract::<Self>() {
            check_money_currency(self, &other_money)?;
            ArithmeticOperation::Mul
                .checked_decimal(self.as_decimal(), other_money.as_decimal())?
                .into_py_any(py)
        } else if let Some(other_dec) = extract_arithmetic_decimal(other) {
            ArithmeticOperation::Mul
                .checked_decimal(self.as_decimal(), other_dec)?
                .into_py_any(py)
        } else {
            let pytype_name = get_pytype_name(other)?;
            Err(to_pytype_err(format!(
                "Unsupported type for __mul__, was `{pytype_name}`"
            )))
        }
    }

    fn __rmul__(&self, other: &Bound<'_, PyAny>, py: Python) -> PyResult<Py<PyAny>> {
        if other.is_instance_of::<PyFloat>() {
            let other_float: f64 = other.extract()?;
            ArithmeticOperation::Mul
                .checked_f64(other_float, self.as_f64_checked()?)?
                .into_py_any(py)
        } else if let Ok(other_money) = other.extract::<Self>() {
            check_money_currency(&other_money, self)?;
            ArithmeticOperation::Mul
                .checked_decimal(other_money.as_decimal(), self.as_decimal())?
                .into_py_any(py)
        } else if let Some(other_dec) = extract_arithmetic_decimal(other) {
            ArithmeticOperation::Mul
                .checked_decimal(other_dec, self.as_decimal())?
                .into_py_any(py)
        } else {
            let pytype_name = get_pytype_name(other)?;
            Err(to_pytype_err(format!(
                "Unsupported type for __rmul__, was `{pytype_name}`"
            )))
        }
    }

    fn __truediv__(&self, other: &Bound<'_, PyAny>, py: Python) -> PyResult<Py<PyAny>> {
        if other.is_instance_of::<PyFloat>() {
            let other_float: f64 = other.extract()?;
            ArithmeticOperation::Div
                .checked_f64(self.as_f64_checked()?, other_float)?
                .into_py_any(py)
        } else if let Ok(other_money) = other.extract::<Self>() {
            check_money_currency(self, &other_money)?;
            ArithmeticOperation::Div
                .checked_decimal(self.as_decimal(), other_money.as_decimal())?
                .into_py_any(py)
        } else if let Some(other_dec) = extract_arithmetic_decimal(other) {
            ArithmeticOperation::Div
                .checked_decimal(self.as_decimal(), other_dec)?
                .into_py_any(py)
        } else {
            let pytype_name = get_pytype_name(other)?;
            Err(to_pytype_err(format!(
                "Unsupported type for __truediv__, was `{pytype_name}`"
            )))
        }
    }

    fn __rtruediv__(&self, other: &Bound<'_, PyAny>, py: Python) -> PyResult<Py<PyAny>> {
        if other.is_instance_of::<PyFloat>() {
            let other_float: f64 = other.extract()?;
            ArithmeticOperation::Div
                .checked_f64(other_float, self.as_f64_checked()?)?
                .into_py_any(py)
        } else if let Ok(other_money) = other.extract::<Self>() {
            check_money_currency(&other_money, self)?;
            ArithmeticOperation::Div
                .checked_decimal(other_money.as_decimal(), self.as_decimal())?
                .into_py_any(py)
        } else if let Some(other_dec) = extract_arithmetic_decimal(other) {
            ArithmeticOperation::Div
                .checked_decimal(other_dec, self.as_decimal())?
                .into_py_any(py)
        } else {
            let pytype_name = get_pytype_name(other)?;
            Err(to_pytype_err(format!(
                "Unsupported type for __rtruediv__, was `{pytype_name}`"
            )))
        }
    }

    fn __floordiv__(&self, other: &Bound<'_, PyAny>, py: Python) -> PyResult<Py<PyAny>> {
        if other.is_instance_of::<PyFloat>() {
            let other_float: f64 = other.extract()?;
            ArithmeticOperation::Div
                .checked_f64(self.as_f64_checked()?, other_float)?
                .floor()
                .into_py_any(py)
        } else if let Ok(other_money) = other.extract::<Self>() {
            check_money_currency(self, &other_money)?;
            ArithmeticOperation::Div
                .checked_decimal(self.as_decimal(), other_money.as_decimal())?
                .floor()
                .into_py_any(py)
        } else if let Some(other_dec) = extract_arithmetic_decimal(other) {
            ArithmeticOperation::Div
                .checked_decimal(self.as_decimal(), other_dec)?
                .floor()
                .into_py_any(py)
        } else {
            let pytype_name = get_pytype_name(other)?;
            Err(to_pytype_err(format!(
                "Unsupported type for __floordiv__, was `{pytype_name}`"
            )))
        }
    }

    fn __rfloordiv__(&self, other: &Bound<'_, PyAny>, py: Python) -> PyResult<Py<PyAny>> {
        if other.is_instance_of::<PyFloat>() {
            let other_float: f64 = other.extract()?;
            ArithmeticOperation::Div
                .checked_f64(other_float, self.as_f64_checked()?)?
                .floor()
                .into_py_any(py)
        } else if let Ok(other_money) = other.extract::<Self>() {
            check_money_currency(&other_money, self)?;
            ArithmeticOperation::Div
                .checked_decimal(other_money.as_decimal(), self.as_decimal())?
                .floor()
                .into_py_any(py)
        } else if let Some(other_dec) = extract_arithmetic_decimal(other) {
            ArithmeticOperation::Div
                .checked_decimal(other_dec, self.as_decimal())?
                .floor()
                .into_py_any(py)
        } else {
            let pytype_name = get_pytype_name(other)?;
            Err(to_pytype_err(format!(
                "Unsupported type for __rfloordiv__, was `{pytype_name}`"
            )))
        }
    }

    fn __mod__(&self, other: &Bound<'_, PyAny>, py: Python) -> PyResult<Py<PyAny>> {
        if other.is_instance_of::<PyFloat>() {
            let other_float: f64 = other.extract()?;
            ArithmeticOperation::Rem
                .checked_f64(self.as_f64_checked()?, other_float)?
                .into_py_any(py)
        } else if let Ok(other_money) = other.extract::<Self>() {
            check_money_currency(self, &other_money)?;
            ArithmeticOperation::Rem
                .checked_decimal(self.as_decimal(), other_money.as_decimal())?
                .into_py_any(py)
        } else if let Some(other_dec) = extract_arithmetic_decimal(other) {
            ArithmeticOperation::Rem
                .checked_decimal(self.as_decimal(), other_dec)?
                .into_py_any(py)
        } else {
            let pytype_name = get_pytype_name(other)?;
            Err(to_pytype_err(format!(
                "Unsupported type for __mod__, was `{pytype_name}`"
            )))
        }
    }

    fn __rmod__(&self, other: &Bound<'_, PyAny>, py: Python) -> PyResult<Py<PyAny>> {
        if other.is_instance_of::<PyFloat>() {
            let other_float: f64 = other.extract()?;
            ArithmeticOperation::Rem
                .checked_f64(other_float, self.as_f64_checked()?)?
                .into_py_any(py)
        } else if let Ok(other_money) = other.extract::<Self>() {
            check_money_currency(&other_money, self)?;
            ArithmeticOperation::Rem
                .checked_decimal(other_money.as_decimal(), self.as_decimal())?
                .into_py_any(py)
        } else if let Some(other_dec) = extract_arithmetic_decimal(other) {
            ArithmeticOperation::Rem
                .checked_decimal(other_dec, self.as_decimal())?
                .into_py_any(py)
        } else {
            let pytype_name = get_pytype_name(other)?;
            Err(to_pytype_err(format!(
                "Unsupported type for __rmod__, was `{pytype_name}`"
            )))
        }
    }

    fn __neg__(&self) -> Self {
        -*self
    }

    fn __pos__(&self) -> Self {
        *self
    }

    fn __abs__(&self) -> Self {
        self.abs()
    }

    fn __int__(&self) -> MoneyRaw {
        let scale = MoneyRaw::try_from(raw_scale(self.currency.precision))
            .expect("effective raw scale should fit in MoneyRaw");
        self.raw() / scale
    }

    fn __float__(&self) -> PyResult<f64> {
        self.as_f64_checked()
    }

    #[pyo3(signature = (ndigits=None))]
    fn __round__(&self, ndigits: Option<u32>) -> Decimal {
        self.as_decimal()
            .round_dp_with_strategy(ndigits.unwrap_or(0), RoundingStrategy::MidpointNearestEven)
    }

    fn __repr__(&self) -> String {
        format!("{self:?}")
    }

    fn __str__(&self) -> String {
        self.to_string()
    }

    /// Returns the stored fixed-point integer without rescaling.
    ///
    /// Use this for serialization and explicit fixed-point conversions. Prefer domain
    /// operations for calculations; the storage scale can differ from display precision.
    ///
    /// Direct field access is restricted to this crate:
    ///
    /// ```compile_fail
    /// use nautilus_model::types::Money;
    /// let value = Money::from("1 USD");
    /// let raw = value.raw;
    /// ```
    #[getter(raw)]
    fn py_raw(&self) -> MoneyRaw {
        self.raw()
    }

    #[getter]
    fn currency(&self) -> Currency {
        self.currency
    }

    /// Creates a new `Money` instance with a value of zero with the given `Currency`.
    #[staticmethod]
    #[pyo3(name = "zero")]
    fn py_zero(currency: Currency) -> PyResult<Self> {
        Self::from_raw_checked(0, currency).map_err(correctness_error_to_pyvalue_err)
    }

    /// Creates a new `Money` instance from the given `raw` fixed-point value and the specified `currency`.
    #[staticmethod]
    #[pyo3(name = "from_raw")]
    fn py_from_raw(raw: MoneyRaw, currency: Currency) -> PyResult<Self> {
        Self::from_raw_checked(raw, currency).map_err(correctness_error_to_pyvalue_err)
    }

    /// Creates a new `Money` from a `Decimal` value with specified currency.
    ///
    /// This method provides more reliable parsing by using Decimal arithmetic
    /// to avoid floating-point precision issues during conversion.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The decimal value cannot be converted to the raw representation.
    /// - Overflow occurs during scaling.
    #[staticmethod]
    #[pyo3(name = "from_decimal")]
    fn py_from_decimal(value: Decimal, currency: Currency) -> PyResult<Self> {
        Self::from_decimal(value, currency).map_err(to_pyvalue_err)
    }

    #[staticmethod]
    #[pyo3(name = "from_str")]
    fn py_from_str(value: &str) -> PyResult<Self> {
        Self::from_str(value).map_err(to_pyvalue_err)
    }

    /// Creates money without rounding to the currency precision.
    ///
    /// The native fixed-point scale limits the amount precision. The currency
    /// identity and its default precision remain unchanged.
    ///
    /// # Errors
    ///
    /// Returns an error if the currency precision is invalid, the amount loses precision at the
    /// native scale, or the amount exceeds money bounds.
    #[staticmethod]
    #[pyo3(name = "from_decimal_exact")]
    fn py_from_decimal_exact(
        #[gen_stub(override_type(type_repr = "decimal.Decimal", imports = ("decimal",)))]
        value: &Bound<'_, PyAny>,
        currency: Currency,
    ) -> PyResult<Self> {
        let decimal_type = value.py().import("decimal")?.getattr("Decimal")?;
        if !value.is_instance(&decimal_type)? {
            return Err(to_pytype_err("value must be a Decimal"));
        }

        let amount = value.str()?;
        Self::from_decimal_str_exact(&amount.to_cow()?, currency).map_err(to_pyvalue_err)
    }

    /// Parses an amount and currency without rounding to the currency precision.
    ///
    /// # Errors
    ///
    /// Returns an error if the input is invalid, its currency is unknown, or its amount
    /// is not exactly representable at the native scale within money bounds.
    #[staticmethod]
    #[pyo3(name = "from_str_exact")]
    fn py_from_str_exact(value: &str) -> PyResult<Self> {
        Self::from_str_exact(value).map_err(to_pyvalue_err)
    }

    /// Returns `true` if the value of this instance is zero.
    #[pyo3(name = "is_zero")]
    fn py_is_zero(&self) -> bool {
        self.is_zero()
    }

    /// Returns `true` if the value of this instance is positive (> 0).
    #[pyo3(name = "is_positive")]
    fn py_is_positive(&self) -> bool {
        self.is_positive()
    }

    /// Returns the value of this instance as a `Decimal`.
    ///
    /// Preserves stored fractional digits beyond the currency precision. Values whose
    /// significant digits exceed the 96-bit mantissa of Rust `Decimal` can lose scale during conversion.
    #[pyo3(name = "as_decimal")]
    fn py_as_decimal(&self) -> Decimal {
        self.as_decimal()
    }

    #[pyo3(name = "as_double")]
    fn py_as_double(&self) -> PyResult<f64> {
        self.as_f64_checked()
    }

    #[pyo3(name = "to_formatted_str")]
    fn py_to_formatted_str(&self) -> String {
        self.to_formatted_string()
    }

    /// Performs a checked addition, returning `None` on raw integer overflow, when
    /// the result falls outside `[MONEY_RAW_MIN, MONEY_RAW_MAX]`, or when the operands
    /// have mixed raw scales (e.g. a wei-scaled `Money` and a `FIXED_SCALAR`-scaled
    /// `Money`, even if their currency codes match).
    #[pyo3(name = "checked_add")]
    fn py_checked_add(&self, other: Self) -> PyResult<Option<Self>> {
        if self.currency != other.currency {
            return Err(to_pyvalue_err(format!(
                "Currency mismatch: cannot add {} to {}",
                other.currency.code, self.currency.code
            )));
        }

        Ok(self.checked_add(other))
    }

    /// Performs a checked subtraction, returning `None` on raw integer underflow, when
    /// the result falls outside `[MONEY_RAW_MIN, MONEY_RAW_MAX]`, or when the operands
    /// have mixed raw scales (e.g. a wei-scaled `Money` and a `FIXED_SCALAR`-scaled
    /// `Money`, even if their currency codes match).
    #[pyo3(name = "checked_sub")]
    fn py_checked_sub(&self, other: Self) -> PyResult<Option<Self>> {
        if self.currency != other.currency {
            return Err(to_pyvalue_err(format!(
                "Currency mismatch: cannot subtract {} from {}",
                other.currency.code, self.currency.code
            )));
        }

        Ok(self.checked_sub(other))
    }
}

fn check_money_currency(lhs: &Money, rhs: &Money) -> PyResult<()> {
    if lhs.currency != rhs.currency {
        return Err(to_pyvalue_err(format!(
            "Currency mismatch: {} vs {}",
            lhs.currency.code, rhs.currency.code
        )));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use pyo3::Python;
    use rstest::rstest;
    use rust_decimal::Decimal;

    use super::*;
    use crate::{
        enums::CurrencyType,
        types::{
            fixed::FIXED_PRECISION,
            money::{MONEY_RAW_MAX, MONEY_RAW_MIN},
        },
    };

    #[rstest]
    #[case("0", 0)]
    #[case("0.000000001", 0)]
    #[case("-0.000000001", 0)]
    #[case("1.999999999", 1)]
    #[case("-1.999999999", -1)]
    #[case("50.25", 50)]
    #[case("9007199253.999999999", 9_007_199_253)]
    fn test_int_uses_exact_raw_value(#[case] value: &str, #[case] expected: i64) {
        let currency = Currency::new("TST9", 9, 0, "Test 9dp", CurrencyType::Crypto);
        let money = Money::from_decimal(Decimal::from_str(value).unwrap(), currency).unwrap();

        assert_eq!(money.__int__(), MoneyRaw::from(expected));
    }

    #[rstest]
    fn test_int_preserves_domain_boundaries() {
        let currency = Currency::new(
            "TST",
            FIXED_PRECISION,
            0,
            "Test fixed precision",
            CurrencyType::Crypto,
        );

        let expected_max: MoneyRaw = if cfg!(feature = "high-precision") {
            17_014_118_346_046
        } else {
            9_223_372_036
        };

        let expected_min = -expected_max;

        assert_eq!(
            Money::from_raw(MONEY_RAW_MAX, currency).__int__(),
            expected_max
        );
        assert_eq!(
            Money::from_raw(MONEY_RAW_MIN, currency).__int__(),
            expected_min
        );
    }

    #[rstest]
    #[cfg(feature = "defi")]
    fn test_int_uses_defi_raw_scale() {
        let currency = Currency::new(
            "TST18",
            crate::defi::WEI_PRECISION,
            0,
            "Test 18dp",
            CurrencyType::Crypto,
        );

        let money = Money::from_raw(1_999_999_999_999_999_999, currency);

        assert_eq!(money.__int__(), 1);
    }

    #[rstest]
    fn test_py_from_raw_rejects_out_of_range_raw_value() {
        Python::initialize();
        Python::attach(|_| {
            let raw = MONEY_RAW_MAX.saturating_add(1);
            let error = Money::py_from_raw(raw, Currency::USD()).unwrap_err();

            assert_eq!(
                error.to_string(),
                format!(
                    "ValueError: `raw` value {raw} exceeded bounds [{MONEY_RAW_MIN}, {MONEY_RAW_MAX}] for Money"
                )
            );
        });
    }

    #[rstest]
    fn test_py_zero_handles_currency_precision() {
        Python::initialize();
        Python::attach(|_| {
            #[cfg(feature = "defi")]
            let max_precision = crate::defi::WEI_PRECISION;
            #[cfg(not(feature = "defi"))]
            let max_precision = FIXED_PRECISION;

            let currency = Currency::new(
                "TST",
                max_precision,
                0,
                "Test currency",
                CurrencyType::Crypto,
            );

            let money = Money::py_zero(currency).unwrap();
            let invalid_precision = max_precision + 1;
            let mut invalid_currency = currency;
            invalid_currency.precision = invalid_precision;
            let precision_error = Money::py_zero(invalid_currency).unwrap_err();

            let precision_name = if cfg!(feature = "defi") {
                "WEI_PRECISION"
            } else {
                "FIXED_PRECISION"
            };

            assert_eq!(money.raw(), 0);
            assert_eq!(money.currency, currency);
            assert_eq!(
                precision_error.to_string(),
                format!(
                    "ValueError: `precision` exceeded maximum `{precision_name}` ({max_precision}), was {invalid_precision}"
                )
            );
        });
    }
}
