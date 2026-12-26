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

use nautilus_core::{
    UUID4,
    python::{IntoPyObjectNautilusExt, serialization::from_dict_pyo3},
};
use pyo3::{basic::CompareOp, prelude::*, types::PyDict};
use rust_decimal::Decimal;

use crate::{
    enums::{AvgPxReconciliation, PositionSide},
    identifiers::{AccountId, InstrumentId, PositionId},
    reports::position::PositionStatusReport,
    types::Quantity,
};

#[pyo3_stub_gen::derive::gen_stub_pymethods]
#[pymethods]
impl PositionStatusReport {
    /// Represents a position status at a point in time.
    ///
    /// When `avg_px_open_precision` is set, reconciliation accepts `avg_px_open` within one unit at
    /// that precision on top of its relative tolerance. A precision above 28 adds no allowance.
    #[new]
    #[pyo3(signature = (account_id, instrument_id, position_side, quantity, ts_last, ts_init, report_id=None, venue_position_id=None, avg_px_open=None, avg_px_open_reconciliation=None, avg_px_open_precision=None, liquidation_price=None))]
    #[expect(clippy::too_many_arguments)]
    fn py_new(
        account_id: AccountId,
        instrument_id: InstrumentId,
        position_side: PositionSide,
        quantity: Quantity,
        ts_last: u64,
        ts_init: u64,
        report_id: Option<UUID4>,
        venue_position_id: Option<PositionId>,
        avg_px_open: Option<Decimal>,
        avg_px_open_reconciliation: Option<AvgPxReconciliation>,
        avg_px_open_precision: Option<u8>,
        liquidation_price: Option<Decimal>,
    ) -> Self {
        let report = Self::new(
            account_id,
            instrument_id,
            position_side,
            quantity,
            ts_last.into(),
            ts_init.into(),
            report_id,
            venue_position_id,
            avg_px_open,
        );

        Self {
            avg_px_open_reconciliation: avg_px_open_reconciliation.unwrap_or_default(),
            avg_px_open_precision,
            liquidation_price,
            ..report
        }
    }

    fn __richcmp__(&self, other: &Self, op: CompareOp, py: Python<'_>) -> Py<PyAny> {
        match op {
            CompareOp::Eq => self.eq(other).into_py_any_unwrap(py),
            CompareOp::Ne => self.ne(other).into_py_any_unwrap(py),
            _ => py.NotImplemented(),
        }
    }

    fn __repr__(&self) -> String {
        self.to_string()
    }

    fn __str__(&self) -> String {
        self.to_string()
    }

    #[getter]
    #[pyo3(name = "account_id")]
    const fn py_account_id(&self) -> AccountId {
        self.account_id
    }

    #[getter]
    #[pyo3(name = "instrument_id")]
    const fn py_instrument_id(&self) -> InstrumentId {
        self.instrument_id
    }

    #[getter]
    #[pyo3(name = "venue_position_id")]
    const fn py_venue_position_id(&self) -> Option<PositionId> {
        self.venue_position_id
    }

    #[getter]
    #[pyo3(name = "position_side")]
    fn py_position_side(&self) -> PositionSide {
        self.position_side
    }

    #[getter]
    #[pyo3(name = "quantity")]
    const fn py_quantity(&self) -> Quantity {
        self.quantity
    }

    #[getter]
    #[pyo3(name = "avg_px_open")]
    const fn py_avg_px_open(&self) -> Option<Decimal> {
        self.avg_px_open
    }

    #[getter]
    #[pyo3(name = "avg_px_open_reconciliation")]
    const fn py_avg_px_open_reconciliation(&self) -> AvgPxReconciliation {
        self.avg_px_open_reconciliation
    }

    #[getter]
    #[pyo3(name = "avg_px_open_precision")]
    const fn py_avg_px_open_precision(&self) -> Option<u8> {
        self.avg_px_open_precision
    }

    #[getter]
    #[pyo3(name = "liquidation_price")]
    const fn py_liquidation_price(&self) -> Option<Decimal> {
        self.liquidation_price
    }

    #[getter]
    #[pyo3(name = "report_id")]
    const fn py_report_id(&self) -> UUID4 {
        self.report_id
    }

    #[getter]
    #[pyo3(name = "ts_last")]
    const fn py_ts_last(&self) -> u64 {
        self.ts_last.as_u64()
    }

    #[getter]
    #[pyo3(name = "ts_init")]
    const fn py_ts_init(&self) -> u64 {
        self.ts_init.as_u64()
    }

    /// Checks if this is a flat position (quantity is zero).
    #[getter]
    #[pyo3(name = "is_flat")]
    fn py_is_flat(&self) -> bool {
        self.is_flat()
    }

    /// Checks if this is a long position.
    #[getter]
    #[pyo3(name = "is_long")]
    fn py_is_long(&self) -> bool {
        self.is_long()
    }

    /// Checks if this is a short position.
    #[getter]
    #[pyo3(name = "is_short")]
    fn py_is_short(&self) -> bool {
        self.is_short()
    }

    /// Creates a `PositionStatusReport` from a Python dictionary.
    ///
    /// # Errors
    ///
    /// Returns an error if conversion from dict fails.
    #[staticmethod]
    #[pyo3(name = "from_dict")]
    pub fn py_from_dict(py: Python<'_>, values: Py<PyDict>) -> PyResult<Self> {
        from_dict_pyo3(py, values)
    }

    /// Converts the `PositionStatusReport` to a Python dictionary.
    ///
    /// # Errors
    ///
    /// Returns an error if conversion to dict fails.
    #[pyo3(name = "to_dict")]
    pub fn py_to_dict(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let dict = PyDict::new(py);
        dict.set_item("type", stringify!(PositionStatusReport))?;
        dict.set_item("account_id", self.account_id.to_string())?;
        dict.set_item("instrument_id", self.instrument_id.to_string())?;

        match self.venue_position_id {
            Some(venue_position_id) => {
                dict.set_item("venue_position_id", venue_position_id.to_string())?;
            }
            None => dict.set_item("venue_position_id", py.None())?,
        }

        dict.set_item("position_side", self.position_side.to_string())?;
        dict.set_item("quantity", self.quantity.to_string())?;
        dict.set_item("signed_decimal_qty", self.signed_decimal_qty.to_string())?;
        dict.set_item("report_id", self.report_id.to_string())?;
        dict.set_item("ts_last", self.ts_last.as_u64())?;
        dict.set_item("ts_init", self.ts_init.as_u64())?;
        dict.set_item(
            "avg_px_open",
            self.avg_px_open.map(|avg_px_open| avg_px_open.to_string()),
        )?;
        dict.set_item(
            "avg_px_open_reconciliation",
            self.avg_px_open_reconciliation.to_string(),
        )?;
        dict.set_item("avg_px_open_precision", self.avg_px_open_precision)?;
        dict.set_item(
            "liquidation_price",
            self.liquidation_price.map(|price| price.to_string()),
        )?;
        Ok(dict.into())
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;
    use rust_decimal_macros::dec;

    use super::*;

    #[rstest]
    #[case::reported(Some(dec!(0.87654321987654321)))]
    #[case::zero(Some(Decimal::ZERO))]
    #[case::unavailable(None)]
    fn test_position_status_report_python_dict_round_trip(
        #[case] liquidation_price: Option<Decimal>,
    ) {
        Python::initialize();
        Python::attach(|py| {
            let report = PositionStatusReport::py_new(
                AccountId::from("SIM-001"),
                InstrumentId::from("AUDUSD.SIM"),
                PositionSide::Short,
                Quantity::from("100"),
                1_000_000_000,
                2_000_000_000,
                None,
                Some(PositionId::from("P-001")),
                Some(dec!(1.23456)),
                Some(AvgPxReconciliation::OpeningOnly),
                Some(4),
                liquidation_price,
            );

            let values = report.py_to_dict(py).unwrap();
            let restored =
                PositionStatusReport::py_from_dict(py, values.extract(py).unwrap()).unwrap();

            assert_eq!(report.avg_px_open, Some(dec!(1.23456)));
            assert_eq!(
                report.avg_px_open_reconciliation,
                AvgPxReconciliation::OpeningOnly
            );
            assert_eq!(report.avg_px_open_precision, Some(4));
            assert_eq!(report.py_liquidation_price(), liquidation_price);
            assert_eq!(restored, report);
            let object = Bound::new(py, report).unwrap();
            assert!(!object.hasattr("strategy_id").unwrap());
            assert_eq!(
                object
                    .getattr("instrument_id")
                    .unwrap()
                    .extract::<InstrumentId>()
                    .unwrap(),
                InstrumentId::from("AUDUSD.SIM")
            );
        });
    }
}
