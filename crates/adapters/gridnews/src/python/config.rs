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

//! Python bindings for `GridNews` configuration.

use nautilus_core::string::secret::SecretString;
use pyo3::prelude::*;

use crate::config::GridNewsDataClientConfig;

#[pyo3_stub_gen::derive::gen_stub_pymethods]
#[pymethods]
impl GridNewsDataClientConfig {
    /// Settings for a `GridNewsDataClient`.
    ///
    /// Clients read `GRIDNEWS_API_KEY` at construction when the config omits the API key.
    #[new]
    #[pyo3(signature = (api_key=None, base_url_http=None, base_url_ws=None, max_requests_per_second=None))]
    fn py_new(
        api_key: Option<String>,
        base_url_http: Option<String>,
        base_url_ws: Option<String>,
        max_requests_per_second: Option<u32>,
    ) -> Self {
        Self::builder()
            .maybe_api_key(api_key.map(SecretString::from))
            .maybe_base_url_http(base_url_http)
            .maybe_base_url_ws(base_url_ws)
            .maybe_max_requests_per_second(max_requests_per_second)
            .build()
    }

    /// HTTPS or numeric loopback HTTP origin. Defaults to the production Query API.
    #[getter]
    fn base_url_http(&self) -> Option<&str> {
        self.base_url_http.as_deref()
    }

    /// WSS or numeric loopback WS origin. Defaults to the production Stream API.
    #[getter]
    fn base_url_ws(&self) -> Option<&str> {
        self.base_url_ws.as_deref()
    }

    /// Historical search requests per second, in [1, 1000000000]. Defaults to no client-side limit.
    #[getter]
    fn max_requests_per_second(&self) -> Option<u32> {
        self.max_requests_per_second
    }
}
