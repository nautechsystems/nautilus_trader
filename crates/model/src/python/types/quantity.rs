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
    ops::Neg,
    str::FromStr,
};

use nautilus_core::python::{
    correctness_error_to_pyvalue_err, get_pytype_name, to_pytype_err, to_pyvalue_err,
};
use pyo3::{basic::CompareOp, conversion::IntoPyObjectExt, prelude::*, types::PyFloat};
use rust_decimal::{Decimal, RoundingStrategy};

use super::fixed::{
    ArithmeticError, ArithmeticOperation, FloatArithmetic, check_raw_scales,
    extract_arithmetic_decimal,
};
use crate::types::{Quantity, fixed::raw_scale, quantity::QuantityRaw};

#[pyo3_stub_gen::derive::gen_stub_pymethods]
#[pymethods]
impl Quantity {
    /// Represents a quantity with a non-negative value and specified precision.
    ///
    /// Capable of storing either a whole number (no decimal places) of 'contracts'
    /// or 'shares' (instruments denominated in whole units) or a decimal value
    /// containing decimal places for instruments denominated in fractional units.
    ///
    /// Handles up to `FIXED_PRECISION` decimals of precision.
    ///
    /// - `QUANTITY_MAX` - Maximum representable quantity value.
    /// - `QUANTITY_MIN` - 0 (non-negative values only).
    #[new]
    fn py_new(value: f64, precision: u8) -> PyResult<Self> {
        Self::new_checked(value, precision).map_err(to_pyvalue_err)
    }

    fn __reduce__(&self, py: Python) -> PyResult<Py<PyAny>> {
        let from_raw = py.get_type::<Self>().getattr("from_raw")?;
        let args = (self.raw(), self.precision).into_py_any(py)?;
        (from_raw, args).into_py_any(py)
    }

    fn __richcmp__(
        &self,
        other: &Bound<'_, PyAny>,
        op: CompareOp,
        py: Python<'_>,
    ) -> PyResult<Py<PyAny>> {
        if let Ok(other_qty) = other.extract::<Self>() {
            let result = match op {
                CompareOp::Eq => self.eq(&other_qty),
                CompareOp::Ne => self.ne(&other_qty),
                CompareOp::Ge => self.ge(&other_qty),
                CompareOp::Gt => self.gt(&other_qty),
                CompareOp::Le => self.le(&other_qty),
                CompareOp::Lt => self.lt(&other_qty),
            };

            result.into_py_any(py)
        } else if let Ok(other_dec) = other.extract::<Decimal>() {
            let result = match op {
                CompareOp::Eq => self.as_decimal() == other_dec,
                CompareOp::Ne => self.as_decimal() != other_dec,
                CompareOp::Ge => self.as_decimal() >= other_dec,
                CompareOp::Gt => self.as_decimal() > other_dec,
                CompareOp::Le => self.as_decimal() <= other_dec,
                CompareOp::Lt => self.as_decimal() < other_dec,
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
            let other_float: f64 = other.extract()?;
            ArithmeticOperation::Add
                .checked_f64(self.as_f64_checked()?, other_float)?
                .into_py_any(py)
        } else if let Ok(other_qty) = other.extract::<Self>() {
            check_raw_scales(self.precision, other_qty.precision)?;
            (*self)
                .checked_add(other_qty)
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
        } else if let Ok(other_qty) = other.extract::<Self>() {
            check_raw_scales(other_qty.precision, self.precision)?;
            other_qty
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
        } else if let Ok(other_qty) = other.extract::<Self>() {
            check_raw_scales(self.precision, other_qty.precision)?;

            if other_qty > *self {
                return Err(to_pyvalue_err(format!(
                    "Quantity subtraction would result in negative value: {self} - {other_qty}"
                )));
            }

            (*self)
                .checked_sub(other_qty)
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
        } else if let Ok(other_qty) = other.extract::<Self>() {
            check_raw_scales(other_qty.precision, self.precision)?;

            if *self > other_qty {
                return Err(to_pyvalue_err(format!(
                    "Quantity subtraction would result in negative value: {other_qty} - {self}"
                )));
            }

            other_qty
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
        } else if let Ok(other_qty) = other.extract::<Self>() {
            ArithmeticOperation::Mul
                .checked_decimal(self.as_decimal(), other_qty.as_decimal())?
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
        } else if let Ok(other_qty) = other.extract::<Self>() {
            ArithmeticOperation::Mul
                .checked_decimal(other_qty.as_decimal(), self.as_decimal())?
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
        } else if let Ok(other_qty) = other.extract::<Self>() {
            ArithmeticOperation::Div
                .checked_decimal(self.as_decimal(), other_qty.as_decimal())?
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
        } else if let Ok(other_qty) = other.extract::<Self>() {
            ArithmeticOperation::Div
                .checked_decimal(other_qty.as_decimal(), self.as_decimal())?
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
        } else if let Ok(other_qty) = other.extract::<Self>() {
            ArithmeticOperation::Div
                .checked_decimal(self.as_decimal(), other_qty.as_decimal())?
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
        } else if let Ok(other_qty) = other.extract::<Self>() {
            ArithmeticOperation::Div
                .checked_decimal(other_qty.as_decimal(), self.as_decimal())?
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
        } else if let Ok(other_qty) = other.extract::<Self>() {
            ArithmeticOperation::Rem
                .checked_decimal(self.as_decimal(), other_qty.as_decimal())?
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
        } else if let Ok(other_qty) = other.extract::<Self>() {
            ArithmeticOperation::Rem
                .checked_decimal(other_qty.as_decimal(), self.as_decimal())?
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

    fn __neg__(&self) -> Decimal {
        self.as_decimal().neg()
    }

    fn __pos__(&self) -> Self {
        *self
    }

    fn __abs__(&self) -> Self {
        *self
    }

    fn __int__(&self) -> QuantityRaw {
        let scale = QuantityRaw::try_from(raw_scale(self.precision))
            .expect("effective raw scale should fit in QuantityRaw");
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
    /// use nautilus_model::types::Quantity;
    /// let value = Quantity::from("1");
    /// let raw = value.raw;
    /// ```
    #[getter(raw)]
    fn py_raw(&self) -> QuantityRaw {
        self.raw()
    }

    #[getter]
    fn precision(&self) -> u8 {
        self.precision
    }

    /// Creates a new `Quantity` instance from the given `raw` fixed-point value and `precision`.
    #[staticmethod]
    #[pyo3(name = "from_raw")]
    fn py_from_raw(raw: QuantityRaw, precision: u8) -> PyResult<Self> {
        Self::from_raw_checked(raw, precision).map_err(correctness_error_to_pyvalue_err)
    }

    /// Creates a new `Quantity` instance with a value of zero with the given `precision`.
    #[staticmethod]
    #[pyo3(name = "zero")]
    #[pyo3(signature = (precision = 0))]
    fn py_zero(precision: u8) -> PyResult<Self> {
        Self::new_checked(0.0, precision).map_err(to_pyvalue_err)
    }

    #[staticmethod]
    #[pyo3(name = "from_int")]
    fn py_from_int(value: u64) -> PyResult<Self> {
        Self::new_checked(value as f64, 0).map_err(to_pyvalue_err)
    }

    #[staticmethod]
    #[pyo3(name = "from_str")]
    fn py_from_str(value: &str) -> PyResult<Self> {
        Self::from_str(value).map_err(to_pyvalue_err)
    }

    /// Creates a `Quantity` from a `Decimal`, inferring precision up to the supported maximum.
    ///
    /// Preserves the decimal's scale up to `FIXED_PRECISION` (18 with `defi`).
    /// Rounds excess fractional digits using round half to even.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The decimal value is negative.
    /// - The decimal value cannot be converted to the raw representation.
    /// - Overflow occurs during scaling.
    #[staticmethod]
    #[pyo3(name = "from_decimal")]
    fn py_from_decimal(decimal: Decimal) -> PyResult<Self> {
        Self::from_decimal(decimal).map_err(to_pyvalue_err)
    }

    /// Creates a new `Quantity` from a `Decimal` value with specified precision.
    ///
    /// Uses pure integer arithmetic on the Decimal's mantissa and scale for fast conversion.
    /// The value is rounded to the specified precision using banker's rounding (round half to even).
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - `precision` exceeds `FIXED_PRECISION`.
    /// - The decimal value is negative.
    /// - The decimal value cannot be converted to the raw representation.
    /// - Overflow occurs during scaling.
    #[staticmethod]
    #[pyo3(name = "from_decimal_dp")]
    fn py_from_decimal_dp(decimal: Decimal, precision: u8) -> PyResult<Self> {
        Self::from_decimal_dp(decimal, precision).map_err(to_pyvalue_err)
    }

    /// Creates a new `Quantity` from a mantissa/exponent pair using pure integer arithmetic.
    ///
    /// The value is `mantissa * 10^exponent`. This avoids all floating-point and Decimal
    /// operations, making it ideal for exchange data that arrives as mantissa/exponent pairs.
    #[staticmethod]
    #[pyo3(name = "from_mantissa_exponent")]
    fn py_from_mantissa_exponent(mantissa: u64, exponent: i8, precision: u8) -> PyResult<Self> {
        Self::from_mantissa_exponent_checked(mantissa, exponent, precision)
            .map_err(correctness_error_to_pyvalue_err)
    }

    /// Returns `true` if the value of this instance is zero.
    #[pyo3(name = "is_zero")]
    fn py_is_zero(&self) -> bool {
        self.is_zero()
    }

    /// Returns `true` if the value of this instance is position (> 0).
    #[pyo3(name = "is_positive")]
    fn py_is_positive(&self) -> bool {
        self.is_positive()
    }

    /// Returns the value of this instance as a `Decimal`.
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

    /// Computes a saturating subtraction between two quantities, logging when clamped.
    ///
    /// Operands must use the same effective fixed-point scale. The Python binding raises
    /// `ValueError` for mismatched scales.
    ///
    /// When `rhs` is greater than `self`, the result is clamped to zero and a warning is logged.
    /// Precision follows the `Sub` implementation: uses the maximum precision of both operands.
    #[pyo3(name = "saturating_sub")]
    fn py_saturating_sub(&self, other: Self) -> PyResult<Self> {
        check_raw_scales(self.precision, other.precision)?;
        Ok(self.saturating_sub(other))
    }

    /// Performs a checked addition, returning `None` on raw integer overflow, when the
    /// result exceeds `QUANTITY_RAW_MAX`, when either operand is `QUANTITY_UNDEF`, or
    /// when the operands have mixed raw scales (one at `FIXED_PRECISION` scale, the
    /// other at a defi `WEI_PRECISION` scale).
    ///
    /// Precision follows the `Add` implementation: uses the maximum precision of both operands.
    #[pyo3(name = "checked_add")]
    fn py_checked_add(&self, other: Self) -> Option<Self> {
        self.checked_add(other)
    }

    /// Performs a checked subtraction, returning `None` if `rhs` is greater than `self`,
    /// when either operand is `QUANTITY_UNDEF`, or when the operands have mixed raw
    /// scales (one at `FIXED_PRECISION` scale, the other at a defi `WEI_PRECISION` scale).
    ///
    /// Precision follows the `Sub` implementation: uses the maximum precision of both operands.
    #[pyo3(name = "checked_sub")]
    fn py_checked_sub(&self, other: Self) -> Option<Self> {
        self.checked_sub(other)
    }
}

#[cfg(test)]
mod tests {
    use pyo3::Python;
    use rstest::rstest;

    use super::*;
    use crate::types::{fixed::FIXED_PRECISION, quantity::QUANTITY_RAW_MAX};

    #[rstest]
    #[cfg(feature = "defi")]
    fn test_saturating_sub_rejects_mixed_scales_without_panicking() {
        Python::initialize();
        Python::attach(|py| {
            let lhs = Quantity::from_raw(10_u128.pow(18), 18);
            let rhs = Quantity::from_raw(10_u128.pow(16), 16);
            let error = lhs.py_saturating_sub(rhs).unwrap_err();
            assert!(error.is_instance_of::<pyo3::exceptions::PyValueError>(py));
        });
    }

    #[rstest]
    #[case("0", 0)]
    #[case("0.000000001", 0)]
    #[case("1.999999999", 1)]
    #[case("50.25", 50)]
    #[case("9007199253.999999999", 9_007_199_253)]
    fn test_int_uses_exact_raw_value(#[case] value: &str, #[case] expected: u64) {
        let quantity = Quantity::from_str(value).unwrap();

        assert_eq!(quantity.__int__(), QuantityRaw::from(expected));
    }

    #[rstest]
    fn test_int_preserves_domain_maximum() {
        let expected: QuantityRaw = if cfg!(feature = "high-precision") {
            34_028_236_692_093
        } else {
            18_446_744_073
        };

        assert_eq!(
            Quantity::from_raw(QUANTITY_RAW_MAX, FIXED_PRECISION).__int__(),
            expected
        );
    }

    #[rstest]
    #[cfg(feature = "defi")]
    fn test_int_uses_defi_raw_scale() {
        let quantity = Quantity::from_raw(1_999_999_999_999_999_999, crate::defi::WEI_PRECISION);

        assert_eq!(quantity.__int__(), 1);
    }

    #[rstest]
    fn test_py_from_raw_rejects_out_of_range_raw_value() {
        Python::initialize();
        Python::attach(|_| {
            let raw = QUANTITY_RAW_MAX.saturating_add(1);
            let error = Quantity::py_from_raw(raw, 0).unwrap_err();

            assert_eq!(
                error.to_string(),
                format!("ValueError: raw value {raw} exceeds QUANTITY_RAW_MAX={QUANTITY_RAW_MAX}")
            );
        });
    }

    #[rstest]
    fn test_py_from_raw_rejects_spurious_digits() {
        Python::initialize();
        Python::attach(|_| {
            let precision = FIXED_PRECISION - 1;
            let error = Quantity::py_from_raw(1, precision).unwrap_err();

            assert_eq!(
                error.to_string(),
                format!(
                    "ValueError: Invalid fixed-point raw value 1 for precision {precision}: \
                 remainder 1 when divided by scale 10. Raw value should be a multiple of 10. \
                 This indicates data corruption or incorrect precision/scaling upstream"
                )
            );
        });
    }

    #[rstest]
    fn test_py_from_mantissa_exponent_handles_precision_and_overflow() {
        Python::initialize();
        Python::attach(|_| {
            #[cfg(feature = "defi")]
            let max_precision = crate::defi::WEI_PRECISION;
            #[cfg(not(feature = "defi"))]
            let max_precision = FIXED_PRECISION;

            let exponent = -i8::try_from(max_precision).unwrap();
            let quantity = Quantity::py_from_mantissa_exponent(1, exponent, max_precision).unwrap();
            let invalid_precision = max_precision + 1;
            let precision_error =
                Quantity::py_from_mantissa_exponent(1, 0, invalid_precision).unwrap_err();
            let overflow_error = Quantity::py_from_mantissa_exponent(u64::MAX, 100, 0).unwrap_err();

            let precision_name = if cfg!(feature = "defi") {
                "WEI_PRECISION"
            } else {
                "FIXED_PRECISION"
            };

            assert_eq!(quantity.raw(), 1);
            assert_eq!(quantity.precision, max_precision);
            assert_eq!(
                precision_error.to_string(),
                format!(
                    "ValueError: `precision` exceeded maximum `{precision_name}` ({max_precision}), was {invalid_precision}"
                )
            );
            assert_eq!(
                overflow_error.to_string(),
                "ValueError: Overflow in Quantity::from_mantissa_exponent \
                 (mantissa=18446744073709551615, exponent=100, precision=0)"
            );
        });
    }
}
