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

use indexmap::IndexMap;
use nautilus_core::{
    UUID4,
    python::{
        IntoPyObjectNautilusExt,
        serialization::{from_dict_pyo3, to_pyobject_pyo3},
    },
};
use pyo3::{basic::CompareOp, prelude::*, types::PyDict};

use crate::{
    identifiers::{AccountId, ClientId, InstrumentId, Venue, VenueOrderId},
    reports::{
        fill::FillReport, mass_status::ExecutionMassStatus, order::OrderStatusReport,
        position::PositionStatusReport,
    },
};

#[pyo3_stub_gen::derive::gen_stub_pymethods]
#[pymethods]
impl ExecutionMassStatus {
    /// Represents an execution mass status report for an execution client - including
    /// status of all orders, trades for those orders and open positions.
    #[new]
    #[pyo3(signature = (client_id, account_id, venue, ts_init, report_id=None))]
    fn py_new(
        client_id: ClientId,
        account_id: AccountId,
        venue: Venue,
        ts_init: u64,
        report_id: Option<UUID4>,
    ) -> Self {
        Self::new(client_id, account_id, venue, ts_init.into(), report_id)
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
    #[pyo3(name = "client_id")]
    const fn py_client_id(&self) -> ClientId {
        self.client_id
    }

    #[getter]
    #[pyo3(name = "account_id")]
    const fn py_account_id(&self) -> AccountId {
        self.account_id
    }

    #[getter]
    #[pyo3(name = "venue")]
    const fn py_venue(&self) -> Venue {
        self.venue
    }

    #[getter]
    #[pyo3(name = "report_id")]
    const fn py_report_id(&self) -> UUID4 {
        self.report_id
    }

    #[getter]
    #[pyo3(name = "ts_init")]
    const fn py_ts_init(&self) -> u64 {
        self.ts_init.as_u64()
    }

    /// Returns the lower timestamp bound applied to historical reports.
    #[getter]
    #[pyo3(name = "lookback_start")]
    fn py_lookback_start(&self) -> Option<u64> {
        self.lookback_start().map(|timestamp| timestamp.as_u64())
    }

    /// Returns whether every report source required for this mass status completed.
    #[getter]
    #[pyo3(name = "reports_complete")]
    const fn py_reports_complete(&self) -> bool {
        self.reports_complete()
    }

    /// Get a copy of the order reports map.
    #[getter]
    #[pyo3(name = "order_reports")]
    fn py_order_reports(&self) -> IndexMap<VenueOrderId, OrderStatusReport> {
        self.order_reports()
    }

    /// Returns a copy of the order fills grouped by venue order ID.
    ///
    /// Use `Self.position_settlements` for account settlements.
    #[getter]
    #[pyo3(name = "fill_reports")]
    fn py_fill_reports(&self) -> IndexMap<VenueOrderId, Vec<FillReport>> {
        self.fill_reports()
    }

    /// Get a copy of the position reports map.
    #[getter]
    #[pyo3(name = "position_reports")]
    fn py_position_reports(&self) -> IndexMap<InstrumentId, Vec<PositionStatusReport>> {
        self.position_reports()
    }

    /// Add order reports to the mass status.
    #[pyo3(name = "add_order_reports")]
    fn py_add_order_reports(&mut self, reports: Vec<OrderStatusReport>) {
        self.add_order_reports(reports);
    }

    /// Adds fill reports, keeping position settlements separate from order fills.
    #[pyo3(name = "add_fill_reports")]
    fn py_add_fill_reports(&mut self, reports: Vec<FillReport>) {
        self.add_fill_reports(reports);
    }

    /// Add position reports to the mass status.
    #[pyo3(name = "add_position_reports")]
    fn py_add_position_reports(&mut self, reports: Vec<PositionStatusReport>) {
        self.add_position_reports(reports);
    }

    /// Creates an `ExecutionMassStatus` from a Python dictionary.
    ///
    /// # Errors
    ///
    /// Returns an error if conversion from dict fails.
    #[staticmethod]
    #[pyo3(name = "from_dict")]
    pub fn py_from_dict(py: Python<'_>, values: Py<PyDict>) -> PyResult<Self> {
        from_dict_pyo3(py, values)
    }

    #[pyo3(name = "to_dict")]
    fn py_to_dict(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let dict = PyDict::new(py);
        dict.set_item("type", stringify!(ExecutionMassStatus))?;
        dict.set_item("client_id", self.client_id.to_string())?;
        dict.set_item("account_id", self.account_id.to_string())?;
        dict.set_item("venue", self.venue.to_string())?;
        dict.set_item("report_id", self.report_id.to_string())?;
        dict.set_item("ts_init", self.ts_init.as_u64())?;
        dict.set_item(
            "lookback_start",
            self.lookback_start().map(|timestamp| timestamp.as_u64()),
        )?;
        dict.set_item("reports_complete", self.reports_complete())?;

        let order_reports_dict = PyDict::new(py);
        for (key, value) in &self.order_reports() {
            order_reports_dict.set_item(key.to_string(), value.py_to_dict(py)?)?;
        }

        dict.set_item("order_reports", order_reports_dict)?;

        let fill_reports_dict = PyDict::new(py);
        for (key, value) in &self.fill_reports() {
            let reports: PyResult<Vec<_>> = value.iter().map(|r| r.py_to_dict(py)).collect();
            fill_reports_dict.set_item(key.to_string(), reports?)?;
        }

        dict.set_item("fill_reports", fill_reports_dict)?;

        let position_reports_dict = PyDict::new(py);
        for (key, value) in &self.position_reports() {
            let reports: PyResult<Vec<_>> = value.iter().map(|r| r.py_to_dict(py)).collect();
            position_reports_dict.set_item(key.to_string(), reports?)?;
        }

        dict.set_item("position_reports", position_reports_dict)?;

        if !self.option_deliveries().is_empty() {
            let deliveries = to_pyobject_pyo3(py, &self.option_deliveries())?;
            dict.set_item("option_deliveries", deliveries)?;
        }

        if !self.position_settlements().is_empty() {
            let settlements: PyResult<Vec<_>> = self
                .position_settlements()
                .iter()
                .map(|report| report.py_to_dict(py))
                .collect();
            dict.set_item("position_settlements", settlements?)?;
        }

        Ok(dict.into())
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;
    use rust_decimal_macros::dec;

    use super::*;
    use crate::{
        data::InstrumentClose, enums::InstrumentCloseType, reports::mass_status::OptionDelivery,
        types::Price,
    };

    #[rstest]
    fn test_execution_mass_status_python_dict_round_trip_preserves_option_delivery() {
        let mut status = ExecutionMassStatus::new(
            ClientId::from("DERIBIT"),
            AccountId::from("DERIBIT-001"),
            Venue::from("DERIBIT"),
            120.into(),
            None,
        );

        let close = InstrumentClose::new(
            InstrumentId::from("BTC-27DEC24-100000-C.DERIBIT"),
            Price::from("0.02"),
            InstrumentCloseType::ContractExpired,
            100.into(),
            110.into(),
        );

        status.set_option_deliveries(vec![OptionDelivery {
            close,
            signed_qty: dec!(-0.1),
        }]);

        Python::initialize();
        Python::attach(|py| {
            let values = status.py_to_dict(py).unwrap();
            let restored =
                ExecutionMassStatus::py_from_dict(py, values.extract(py).unwrap()).unwrap();
            assert_eq!(restored, status);
        });
    }
}
