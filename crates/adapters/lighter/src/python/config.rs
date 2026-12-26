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

//! Python bindings for Lighter configuration.

use nautilus_core::{python::to_pyvalue_err, string::secret::SecretString};
use nautilus_model::identifiers::{AccountId, Venue};
use nautilus_network::websocket::TransportBackend;
use pyo3::{PyResult, pymethods};

use crate::{
    common::enums::{LighterDeployment, LighterEnvironment},
    config::{
        LighterBinaryOptionsConfig, LighterDataClientConfig, LighterExecutionClientConfig,
        validate_binary_options_for_deployment, validate_execution_venue,
        validate_execution_ws_url, validate_market_order_slippage_bps, validate_proxy_url,
        validate_scheduled_cancel_timeout,
    },
    http::query::LighterEventKind,
};

#[pyo3_stub_gen::derive::gen_stub_pymethods]
#[pymethods]
impl LighterBinaryOptionsConfig {
    /// Configuration for opt-in Lighter Core binary options event discovery.
    #[new]
    #[pyo3(signature = (
        creator_account_index = None,
        operator_account_index = None,
        market_deployer = None,
        tag = None,
        event_kind = None,
        event_ids = None,
        market_ids = None,
        active = Some(true),
    ))]
    #[expect(clippy::too_many_arguments)]
    fn py_new(
        creator_account_index: Option<u64>,
        operator_account_index: Option<u64>,
        market_deployer: Option<String>,
        tag: Option<String>,
        event_kind: Option<LighterEventKind>,
        event_ids: Option<Vec<u64>>,
        market_ids: Option<Vec<u64>>,
        active: Option<bool>,
    ) -> PyResult<Self> {
        let config = Self {
            creator_account_index,
            operator_account_index,
            market_deployer,
            tag,
            event_kind,
            event_ids: event_ids.unwrap_or_default(),
            market_ids: market_ids.unwrap_or_default(),
            active,
        };

        config.validate().map_err(to_pyvalue_err)?;
        Ok(config)
    }

    fn __repr__(&self) -> String {
        format!("{self:?}")
    }
}

#[pyo3_stub_gen::derive::gen_stub_pymethods]
#[pymethods]
impl LighterDataClientConfig {
    /// Configuration for the Lighter live data client.
    #[new]
    #[pyo3(signature = (
        base_url_http = None,
        base_url_ws = None,
        proxy_url = None,
        environment = None,
        account_index = None,
        api_key_index = None,
        private_key = None,
        http_timeout_secs = None,
        ws_timeout_secs = None,
        update_instruments_interval_mins = None,
        rest_quota_per_min = None,
        transport_backend = None,
        deployment = None,
        venue = None,
        book_snapshot_timeout_secs = None,
        binary_options = None,
    ))]
    #[expect(clippy::too_many_arguments)]
    fn py_new(
        base_url_http: Option<String>,
        base_url_ws: Option<String>,
        proxy_url: Option<String>,
        environment: Option<LighterEnvironment>,
        account_index: Option<u64>,
        api_key_index: Option<u8>,
        private_key: Option<String>,
        http_timeout_secs: Option<u64>,
        ws_timeout_secs: Option<u64>,
        update_instruments_interval_mins: Option<u64>,
        rest_quota_per_min: Option<u32>,
        transport_backend: Option<TransportBackend>,
        deployment: Option<LighterDeployment>,
        venue: Option<Venue>,
        book_snapshot_timeout_secs: Option<u64>,
        binary_options: Option<LighterBinaryOptionsConfig>,
    ) -> PyResult<Self> {
        let proxy_url = proxy_url.map(SecretString::from);
        validate_proxy_url(proxy_url.as_ref()).map_err(to_pyvalue_err)?;
        let defaults = Self::default();
        let deployment = deployment.unwrap_or(defaults.deployment);
        validate_binary_options_for_deployment(deployment, binary_options.as_ref())
            .map_err(to_pyvalue_err)?;
        Ok(Self {
            environment: environment.unwrap_or(defaults.environment),
            deployment,
            venue,
            account_index,
            api_key_index,
            private_key: private_key.map(SecretString::from),
            base_url_http,
            base_url_ws,
            proxy_url,
            http_timeout_secs: http_timeout_secs.unwrap_or(defaults.http_timeout_secs),
            ws_timeout_secs: ws_timeout_secs.unwrap_or(defaults.ws_timeout_secs),
            update_instruments_interval_mins: update_instruments_interval_mins
                .unwrap_or(defaults.update_instruments_interval_mins),
            book_snapshot_timeout_secs: book_snapshot_timeout_secs
                .unwrap_or(defaults.book_snapshot_timeout_secs),
            rest_quota_per_min,
            transport_backend: transport_backend.unwrap_or(defaults.transport_backend),
            binary_options,
        })
    }

    #[getter]
    const fn has_proxy_url(&self) -> bool {
        self.proxy_url.is_some()
    }

    fn __repr__(&self) -> String {
        stringify!(LighterDataClientConfig).to_string()
    }
}

#[pyo3_stub_gen::derive::gen_stub_pymethods]
#[pymethods]
impl LighterExecutionClientConfig {
    /// Configuration for the Lighter live execution client.
    #[new]
    #[pyo3(signature = (
        account_id,
        account_index = None,
        api_key_index = None,
        private_key = None,
        base_url_http = None,
        base_url_ws = None,
        proxy_url = None,
        environment = None,
        http_timeout_secs = None,
        ws_timeout_secs = None,
        market_order_slippage_bps = None,
        rest_quota_per_min = None,
        sendtx_quota_per_min = None,
        transport_backend = None,
        deployment = None,
        venue = None,
        use_gtd = true,
        scheduled_cancel_timeout_secs = None,
        binary_options = None,
    ))]
    #[expect(clippy::too_many_arguments)]
    fn py_new(
        account_id: AccountId,
        account_index: Option<u64>,
        api_key_index: Option<u8>,
        private_key: Option<String>,
        base_url_http: Option<String>,
        base_url_ws: Option<String>,
        proxy_url: Option<String>,
        environment: Option<LighterEnvironment>,
        http_timeout_secs: Option<u64>,
        ws_timeout_secs: Option<u64>,
        market_order_slippage_bps: Option<u32>,
        rest_quota_per_min: Option<u32>,
        sendtx_quota_per_min: Option<u32>,
        transport_backend: Option<TransportBackend>,
        deployment: Option<LighterDeployment>,
        venue: Option<Venue>,
        use_gtd: bool,
        scheduled_cancel_timeout_secs: Option<u64>,
        binary_options: Option<LighterBinaryOptionsConfig>,
    ) -> PyResult<Self> {
        validate_execution_venue(venue).map_err(to_pyvalue_err)?;
        validate_execution_ws_url(base_url_ws.as_deref()).map_err(to_pyvalue_err)?;
        let proxy_url = proxy_url.map(SecretString::from);
        validate_proxy_url(proxy_url.as_ref()).map_err(to_pyvalue_err)?;
        validate_scheduled_cancel_timeout(scheduled_cancel_timeout_secs).map_err(to_pyvalue_err)?;
        let defaults = Self::default();
        let deployment = deployment.unwrap_or(defaults.deployment);
        validate_binary_options_for_deployment(deployment, binary_options.as_ref())
            .map_err(to_pyvalue_err)?;
        let market_order_slippage_bps =
            market_order_slippage_bps.unwrap_or(defaults.market_order_slippage_bps);
        validate_market_order_slippage_bps(market_order_slippage_bps).map_err(to_pyvalue_err)?;
        Ok(Self {
            environment: environment.unwrap_or(defaults.environment),
            deployment,
            venue,
            account_id,
            account_index,
            api_key_index,
            private_key: private_key.map(SecretString::from),
            base_url_http,
            base_url_ws,
            proxy_url,
            http_timeout_secs: http_timeout_secs.unwrap_or(defaults.http_timeout_secs),
            ws_timeout_secs: ws_timeout_secs.unwrap_or(defaults.ws_timeout_secs),
            market_order_slippage_bps,
            rest_quota_per_min,
            sendtx_quota_per_min,
            transport_backend: transport_backend.unwrap_or(defaults.transport_backend),
            use_gtd,
            scheduled_cancel_timeout_secs,
            binary_options,
        })
    }

    #[getter]
    const fn has_proxy_url(&self) -> bool {
        self.proxy_url.is_some()
    }

    fn __repr__(&self) -> String {
        stringify!(LighterExecutionClientConfig).to_string()
    }
}
