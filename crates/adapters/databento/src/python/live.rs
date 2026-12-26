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

//! Python bindings for the Databento live client.

use std::path::PathBuf;

use nautilus_core::python::{to_pyruntime_err, to_pyvalue_err};
use nautilus_model::{
    identifiers::{InstrumentId, futures::FuturesYearDigits},
    python::{data::data_to_pyobject, instruments::instrument_any_to_pyobject},
};
use pyo3::{IntoPyObjectExt, prelude::*};

use super::types::DatabentoSubscriptionAck;
pub use crate::live::DatabentoLiveClient;
use crate::live::{DatabentoMessage, is_command_send_error};

impl DatabentoLiveClient {
    async fn process_messages(
        mut msg_rx: tokio::sync::mpsc::UnboundedReceiver<DatabentoMessage>,
        callback: Py<PyAny>,
        callback_pyo3: Py<PyAny>,
    ) -> PyResult<()> {
        log::debug!("Processing messages...");
        // Continue to process messages until channel is hung up
        while let Some(msg) = msg_rx.recv().await {
            log::trace!("Received message: {msg:?}");

            match msg {
                DatabentoMessage::Data(data) => Python::attach(|py| -> PyResult<()> {
                    let py_obj = data_to_pyobject(py, data)?;
                    call_python(py, &callback, py_obj);
                    Ok(())
                })?,
                DatabentoMessage::Instrument(data) => {
                    Python::attach(|py| match instrument_any_to_pyobject(py, *data) {
                        Ok(py_obj) => call_python(py, &callback, py_obj),
                        Err(e) => log::error!("Failed creating instrument: {e}"),
                    });
                }
                DatabentoMessage::Status(data) => {
                    Python::attach(|py| -> PyResult<()> {
                        call_python(py, &callback_pyo3, data.into_py_any(py)?);
                        Ok(())
                    })?;
                }
                DatabentoMessage::Imbalance(data) => {
                    Python::attach(|py| -> PyResult<()> {
                        call_python(py, &callback_pyo3, data.into_py_any(py)?);
                        Ok(())
                    })?;
                }
                DatabentoMessage::Statistics(data) => {
                    Python::attach(|py| -> PyResult<()> {
                        call_python(py, &callback_pyo3, data.into_py_any(py)?);
                        Ok(())
                    })?;
                }
                DatabentoMessage::SubscriptionAck(ack) => {
                    Python::attach(|py| -> PyResult<()> {
                        let py_obj = DatabentoSubscriptionAck::from(ack).into_py_any(py)?;
                        call_python(py, &callback_pyo3, py_obj);
                        Ok(())
                    })?;
                }
                DatabentoMessage::Close => {
                    // Graceful close
                    break;
                }
                DatabentoMessage::Error(e) => {
                    // Return error to Python
                    return Err(to_pyruntime_err(e));
                }
            }
        }

        msg_rx.close();
        log::debug!("Closed message receiver");

        Ok(())
    }
}

fn call_python(py: Python, callback: &Py<PyAny>, py_obj: Py<PyAny>) {
    if let Err(e) = callback.call1(py, (py_obj,))
        && !is_cancelled(py, &e)
    {
        log::error!("Error calling Python: {e}");
    }
}

fn is_cancelled(py: Python<'_>, e: &PyErr) -> bool {
    py.import("asyncio")
        .and_then(|module| module.getattr("CancelledError"))
        .is_ok_and(|cancelled_error| e.is_instance(py, &cancelled_error))
}

#[pyo3_stub_gen::derive::gen_stub_pymethods]
#[pymethods]
impl DatabentoLiveClient {
    /// Creates a new `DatabentoLiveClient` instance.
    ///
    /// # Errors
    ///
    /// Returns an error if reading or parsing the publishers file fails.
    #[new]
    #[pyo3(signature = (key, dataset, publishers_filepath, use_exchange_as_venue, bars_timestamp_on_close=None, reconnect_timeout_mins=None, futures_year_digits=None, share_class_space=true))]
    #[expect(
        clippy::too_many_arguments,
        reason = "the Python constructor preserves existing positional parameters"
    )]
    pub fn py_new(
        key: String,
        dataset: String,
        publishers_filepath: PathBuf,
        use_exchange_as_venue: bool,
        bars_timestamp_on_close: Option<bool>,
        reconnect_timeout_mins: Option<i64>,
        futures_year_digits: Option<u8>,
        share_class_space: bool,
    ) -> PyResult<Self> {
        let futures_year_digits = futures_year_digits
            .map(FuturesYearDigits::try_from)
            .transpose()
            .map_err(to_pyvalue_err)?
            .unwrap_or_default();

        Self::new(
            key,
            dataset,
            publishers_filepath,
            use_exchange_as_venue,
            bars_timestamp_on_close,
            reconnect_timeout_mins,
        )
        .map(|client| {
            client
                .with_futures_year_digits(futures_year_digits)
                .with_share_class_space(share_class_space)
        })
        .map_err(to_pyvalue_err)
    }

    #[getter]
    fn dataset(&self) -> &str {
        self.dataset.as_str()
    }

    #[pyo3(name = "is_running")]
    const fn py_is_running(&self) -> bool {
        self.is_running()
    }

    #[pyo3(name = "is_closed")]
    const fn py_is_closed(&self) -> bool {
        self.is_closed()
    }

    /// Subscribes to Databento live data for the requested instruments.
    ///
    /// # Errors
    ///
    /// Returns an error if symbology, schema, timestamp, or precision inputs are invalid,
    /// or if the command cannot be sent to the feed handler.
    #[pyo3(name = "subscribe")]
    #[pyo3(signature = (schema, instrument_ids, start=None, snapshot=None, price_precisions=None, stype_in=None))]
    fn py_subscribe(
        &mut self,
        schema: String,
        instrument_ids: Vec<InstrumentId>,
        start: Option<u64>,
        snapshot: Option<bool>,
        price_precisions: Option<Vec<Option<u8>>>,
        stype_in: Option<String>,
    ) -> PyResult<()> {
        if let Err(e) = self.subscribe(
            schema,
            instrument_ids,
            start,
            snapshot,
            price_precisions,
            stype_in,
        ) {
            return if is_command_send_error(&e) {
                Err(to_pyruntime_err(e))
            } else {
                Err(to_pyvalue_err(e))
            };
        }

        Ok(())
    }

    /// Starts the live feed handler and returns its message receiver.
    ///
    /// # Errors
    ///
    /// Returns an error if the client is already closed, already running, or cannot start.
    #[pyo3(name = "start")]
    fn py_start<'py>(
        &mut self,
        py: Python<'py>,
        callback: Py<PyAny>,
        callback_pyo3: Py<PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let (mut feed_handler, msg_rx) = self.start().map_err(to_pyruntime_err)?;

        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let (proc_handle, feed_handle) = tokio::join!(
                Self::process_messages(msg_rx, callback, callback_pyo3),
                feed_handler.run(),
            );

            proc_handle?;
            feed_handle.map_err(to_pyruntime_err)?;

            log::debug!("Live client completed");
            Ok(())
        })
    }

    /// Closes the live client.
    ///
    /// # Errors
    ///
    /// Returns an error if the client was never started, is already closed, or cannot send
    /// the close command to the feed handler.
    #[pyo3(name = "close")]
    fn py_close(&mut self) -> PyResult<()> {
        self.close().map_err(to_pyruntime_err)
    }
}

#[cfg(test)]
mod tests {
    use std::{ffi::CStr, path::PathBuf};

    use pyo3::exceptions::{PyRuntimeError, PyValueError};
    use rstest::rstest;

    use super::*;

    fn create_test_client() -> DatabentoLiveClient {
        DatabentoLiveClient::new(
            "test-api-key".to_string(),
            "GLBX.MDP3".to_string(),
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("publishers.json"),
            true,
            None,
            None,
        )
        .unwrap()
    }

    #[rstest]
    #[case::cancellation(c"__import__('asyncio').CancelledError()", true)]
    #[case::subclass(
        c"type('Shutdown', (__import__('asyncio').CancelledError,), {})()",
        true
    )]
    #[case::unrelated_message(c"RuntimeError('while handling CancelledError')", false)]
    #[case::unrelated_type(c"type('CancelledError', (Exception,), {})()", false)]
    fn test_is_cancelled(#[case] expression: &CStr, #[case] expected: bool) {
        Python::initialize();
        Python::attach(|py| {
            let exception = py.eval(expression, None, None).unwrap();
            let error = PyErr::from_value(exception);

            assert_eq!(is_cancelled(py, &error), expected);
        });
    }

    #[rstest]
    fn test_py_subscribe_maps_invalid_input_to_value_error() {
        Python::initialize();
        let mut client = create_test_client();

        let err = client
            .py_subscribe(
                "definition".to_string(),
                vec![InstrumentId::from("ES.FUT.GLBX")],
                None,
                None,
                None,
                Some("not-a-stype".to_string()),
            )
            .unwrap_err();

        Python::attach(|py| {
            assert!(err.is_instance_of::<PyValueError>(py));
        });
    }

    #[rstest]
    fn test_py_subscribe_maps_command_send_error_to_runtime_error() {
        Python::initialize();
        let mut client = create_test_client();
        let (feed_handler, msg_rx) = client.start().unwrap();
        drop(feed_handler);
        drop(msg_rx);

        let err = client
            .py_subscribe(
                "definition".to_string(),
                vec![InstrumentId::from("ES.FUT.GLBX")],
                None,
                None,
                None,
                Some("parent".to_string()),
            )
            .unwrap_err();

        Python::attach(|py| {
            assert!(err.is_instance_of::<PyRuntimeError>(py));
        });
    }
}
