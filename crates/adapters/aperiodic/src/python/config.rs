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

//! Python bindings for Aperiodic configuration.

use nautilus_core::string::secret::SecretString;
use pyo3::prelude::*;

use crate::config::AperiodicDataClientConfig;

#[pyo3_stub_gen::derive::gen_stub_pymethods]
#[pymethods]
impl AperiodicDataClientConfig {
    /// Configuration for Aperiodic live data and history.
    ///
    /// When the configuration omits the API key, clients and loaders read `APERIODIC_API_KEY`
    /// at construction.
    #[new]
    #[pyo3(signature = (
        api_key=None,
        base_url_http=None,
        base_url_ws=None,
        base_url_http_binance=None,
        publish_instrument=None,
    ))]
    fn py_new(
        api_key: Option<String>,
        base_url_http: Option<String>,
        base_url_ws: Option<String>,
        base_url_http_binance: Option<String>,
        publish_instrument: Option<bool>,
    ) -> Self {
        Self::builder()
            .maybe_api_key(api_key.map(SecretString::from))
            .maybe_base_url_http(base_url_http)
            .maybe_base_url_ws(base_url_ws)
            .maybe_base_url_http_binance(base_url_http_binance)
            .maybe_publish_instrument(publish_instrument)
            .build()
    }

    /// Aperiodic REST base URL, including the API version prefix.
    #[getter]
    fn base_url_http(&self) -> &str {
        &self.base_url_http
    }

    /// Aperiodic WebSocket endpoint.
    #[getter]
    fn base_url_ws(&self) -> &str {
        &self.base_url_ws
    }

    /// Override for the Binance USD-M HTTP origin used to fetch instrument definitions.
    #[getter]
    fn base_url_http_binance(&self) -> Option<&str> {
        self.base_url_http_binance.as_deref()
    }

    /// Publish the native instrument on connect and serve definition requests.
    ///
    /// Set this to `false` when the Binance client publishes the same instrument.
    #[getter]
    const fn publish_instrument(&self) -> bool {
        self.publish_instrument
    }
}
