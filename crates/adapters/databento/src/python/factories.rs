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

//! Python bindings for the Databento data client factory.

use std::path::PathBuf;

use indexmap::IndexMap;
use nautilus_core::{
    python::{to_pyruntime_err, to_pyvalue_err},
    time::get_atomic_clock_realtime,
};
use nautilus_model::identifiers::{ClientId, futures::FuturesYearDigits};
use pyo3::prelude::*;

use crate::{
    data::{DatabentoDataClient, DatabentoDataClientConfig},
    factories::DatabentoDataClientFactory,
};

#[pyo3_stub_gen::derive::gen_stub_pymethods]
#[pymethods]
impl DatabentoDataClientConfig {
    /// Configuration for the Databento data client.
    #[new]
    #[pyo3(signature = (api_key, publishers_filepath, use_exchange_as_venue=false, bars_timestamp_on_close=true, venue_dataset_map=None, historical_base_url=None, live_gateway_addr=None, futures_year_digits=None, share_class_space=true))]
    #[expect(
        clippy::too_many_arguments,
        reason = "the Python constructor preserves existing positional parameters"
    )]
    fn py_new(
        api_key: String,
        publishers_filepath: PathBuf,
        use_exchange_as_venue: bool,
        bars_timestamp_on_close: bool,
        venue_dataset_map: Option<IndexMap<String, String>>,
        historical_base_url: Option<String>,
        live_gateway_addr: Option<String>,
        futures_year_digits: Option<u8>,
        share_class_space: bool,
    ) -> PyResult<Self> {
        let futures_year_digits = futures_year_digits
            .map(FuturesYearDigits::try_from)
            .transpose()
            .map_err(to_pyvalue_err)?
            .unwrap_or_default();

        let mut config = Self::new(
            api_key,
            publishers_filepath,
            use_exchange_as_venue,
            bars_timestamp_on_close,
        );

        if let Some(venue_dataset_map) = venue_dataset_map {
            config.venue_dataset_map = venue_dataset_map;
        }

        config.historical_base_url = historical_base_url;
        config.live_gateway_addr = live_gateway_addr;
        config.futures_year_digits = futures_year_digits;
        config.share_class_space = share_class_space;

        Ok(config)
    }

    #[getter]
    fn futures_year_digits(&self) -> u8 {
        self.futures_year_digits.into()
    }

    fn __repr__(&self) -> String {
        format!("{self:?}")
    }
}

#[pyo3_stub_gen::derive::gen_stub_pymethods]
#[pymethods]
impl DatabentoDataClientFactory {
    /// Factory for creating Databento data clients.
    #[new]
    fn py_new() -> Self {
        Self
    }

    #[pyo3(name = "name")]
    fn py_name(&self) -> &'static str {
        "DATABENTO"
    }

    /// Creates a new `DatabentoDataClient` instance.
    ///
    /// # Errors
    ///
    /// Returns an error if the client cannot be created or publisher configuration cannot be loaded.
    #[staticmethod]
    #[pyo3(name = "create_live_data_client")]
    #[pyo3(signature = (client_id, api_key, publishers_filepath, use_exchange_as_venue = true, bars_timestamp_on_close = true))]
    pub fn py_create_live_data_client(
        client_id: ClientId,
        api_key: String,
        publishers_filepath: PathBuf,
        use_exchange_as_venue: bool,
        bars_timestamp_on_close: bool,
    ) -> PyResult<DatabentoDataClient> {
        Self::create_live_data_client(
            client_id,
            api_key,
            publishers_filepath,
            use_exchange_as_venue,
            bars_timestamp_on_close,
            get_atomic_clock_realtime(),
        )
        .map_err(to_pyruntime_err)
    }
}
