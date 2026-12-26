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

//! Python bindings for Kraken configuration.

use nautilus_core::{python::to_pyvalue_err, string::secret::SecretString};
use nautilus_model::{enums::AccountType, identifiers::AccountId};
use nautilus_network::websocket::TransportBackend;
use pyo3::prelude::*;

use crate::{
    common::enums::{KrakenEnvironment, KrakenProductType},
    config::{KrakenDataClientConfig, KrakenExecutionClientConfig},
};

#[pyo3_stub_gen::derive::gen_stub_pymethods]
#[pymethods]
impl KrakenDataClientConfig {
    /// Configuration for the Kraken data client.
    #[new]
    #[pyo3(signature = (
        product_type = None,
        environment = None,
        api_key = None,
        api_secret = None,
        base_url = None,
        ws_public_url = None,
        ws_private_url = None,
        ws_l3_url = None,
        validate_l3_checksum = None,
        proxy_url = None,
        timeout_secs = None,
        heartbeat_interval_secs = None,
        ws_idle_timeout_ms = None,
        max_requests_per_second = None,
        transport_backend = None,
        validate_l2_checksum = None,
        book_snapshot_timeout_secs = None,
    ))]
    #[expect(clippy::too_many_arguments)]
    fn py_new(
        product_type: Option<KrakenProductType>,
        environment: Option<KrakenEnvironment>,
        api_key: Option<String>,
        api_secret: Option<String>,
        base_url: Option<String>,
        ws_public_url: Option<String>,
        ws_private_url: Option<String>,
        ws_l3_url: Option<String>,
        validate_l3_checksum: Option<bool>,
        proxy_url: Option<String>,
        timeout_secs: Option<u64>,
        heartbeat_interval_secs: Option<u64>,
        ws_idle_timeout_ms: Option<u64>,
        max_requests_per_second: Option<u32>,
        transport_backend: Option<TransportBackend>,
        validate_l2_checksum: Option<bool>,
        book_snapshot_timeout_secs: Option<u64>,
    ) -> Self {
        let defaults = Self::default();

        Self {
            api_key: api_key.map(SecretString::from),
            api_secret: api_secret.map(SecretString::from),
            product_type: product_type.unwrap_or(defaults.product_type),
            environment: environment.unwrap_or(defaults.environment),
            base_url,
            ws_public_url,
            ws_private_url,
            ws_l3_url,
            validate_l3_checksum: validate_l3_checksum.unwrap_or(defaults.validate_l3_checksum),
            validate_l2_checksum: validate_l2_checksum.unwrap_or(defaults.validate_l2_checksum),
            proxy_url: proxy_url.map(SecretString::from),
            timeout_secs: timeout_secs.unwrap_or(defaults.timeout_secs),
            heartbeat_interval_secs: heartbeat_interval_secs
                .unwrap_or(defaults.heartbeat_interval_secs),
            ws_idle_timeout_ms: ws_idle_timeout_ms.unwrap_or(defaults.ws_idle_timeout_ms),
            max_requests_per_second,
            transport_backend: transport_backend.unwrap_or(defaults.transport_backend),
            book_snapshot_timeout_secs: book_snapshot_timeout_secs
                .unwrap_or(defaults.book_snapshot_timeout_secs),
        }
    }

    #[getter]
    const fn has_proxy_url(&self) -> bool {
        self.proxy_url.is_some()
    }

    /// Returns the configured public WebSocket URL override.
    #[getter]
    fn get_ws_public_url(&self) -> Option<String> {
        self.ws_public_url.clone()
    }

    /// Returns the configured private WebSocket URL override.
    #[getter]
    fn get_ws_private_url(&self) -> Option<String> {
        self.ws_private_url.clone()
    }

    /// Returns the configured L3 WebSocket URL override.
    #[getter]
    fn get_ws_l3_url(&self) -> Option<String> {
        self.ws_l3_url.clone()
    }

    fn __repr__(&self) -> String {
        stringify!(KrakenDataClientConfig).to_string()
    }
}

#[pyo3_stub_gen::derive::gen_stub_pymethods]
#[pymethods]
impl KrakenExecutionClientConfig {
    /// Configuration for the Kraken execution client.
    #[new]
    #[pyo3(signature = (
        account_id,
        api_key,
        api_secret,
        product_type = None,
        environment = None,
        base_url = None,
        ws_url = None,
        proxy_url = None,
        timeout_secs = None,
        heartbeat_interval_secs = None,
        auth_timeout_secs = None,
        max_requests_per_second = None,
        max_retries = None,
        spot_account_type = None,
        default_leverage = None,
        use_spot_position_reports = None,
        spot_positions_quote_currency = None,
        margin_balance_asset = None,
        use_ws_trade = None,
        ws_request_timeout_secs = None,
        transport_backend = None,
    ))]
    #[expect(clippy::too_many_arguments)]
    fn py_new(
        account_id: AccountId,
        api_key: String,
        api_secret: String,
        product_type: Option<KrakenProductType>,
        environment: Option<KrakenEnvironment>,
        base_url: Option<String>,
        ws_url: Option<String>,
        proxy_url: Option<String>,
        timeout_secs: Option<u64>,
        heartbeat_interval_secs: Option<u64>,
        auth_timeout_secs: Option<u64>,
        max_requests_per_second: Option<u32>,
        max_retries: Option<u32>,
        spot_account_type: Option<AccountType>,
        default_leverage: Option<u16>,
        use_spot_position_reports: Option<bool>,
        spot_positions_quote_currency: Option<String>,
        margin_balance_asset: Option<String>,
        use_ws_trade: Option<bool>,
        ws_request_timeout_secs: Option<u64>,
        transport_backend: Option<TransportBackend>,
    ) -> PyResult<Self> {
        let defaults = Self::default();
        let spot_account_type = spot_account_type.unwrap_or(defaults.spot_account_type);
        if default_leverage.is_some() && spot_account_type == AccountType::Cash {
            return Err(to_pyvalue_err(
                "default_leverage requires spot_account_type=Margin",
            ));
        }

        Ok(Self {
            account_id,
            api_key: api_key.into(),
            api_secret: api_secret.into(),
            product_type: product_type.unwrap_or(defaults.product_type),
            environment: environment.unwrap_or(defaults.environment),
            base_url,
            ws_url,
            proxy_url: proxy_url.map(SecretString::from),
            timeout_secs: timeout_secs.unwrap_or(defaults.timeout_secs),
            heartbeat_interval_secs: heartbeat_interval_secs
                .unwrap_or(defaults.heartbeat_interval_secs),
            auth_timeout_secs,
            max_requests_per_second,
            max_retries: max_retries.unwrap_or(defaults.max_retries),
            transport_backend: transport_backend.unwrap_or(defaults.transport_backend),
            spot_account_type,
            default_leverage,
            use_spot_position_reports: use_spot_position_reports
                .unwrap_or(defaults.use_spot_position_reports),
            spot_positions_quote_currency: spot_positions_quote_currency
                .unwrap_or(defaults.spot_positions_quote_currency),
            margin_balance_asset,
            use_ws_trade: use_ws_trade.unwrap_or(defaults.use_ws_trade),
            ws_request_timeout_secs: ws_request_timeout_secs
                .unwrap_or(defaults.ws_request_timeout_secs),
        })
    }

    #[getter]
    const fn has_proxy_url(&self) -> bool {
        self.proxy_url.is_some()
    }

    /// Returns the configured WebSocket URL override.
    #[getter]
    fn get_ws_url(&self) -> Option<String> {
        self.ws_url.clone()
    }

    fn __repr__(&self) -> String {
        stringify!(KrakenExecutionClientConfig).to_string()
    }
}

#[cfg(test)]
mod tests {
    use pyo3::{
        Python,
        types::{PyAnyMethods, PyTypeMethods},
    };
    use rstest::rstest;

    use super::*;

    /// The checksum option is the last positional parameter, so a positional call binds the proxy
    /// URL to `proxy_url`.
    #[rstest]
    fn data_config_keeps_the_proxy_url_position() {
        Python::initialize();
        Python::attach(|py| {
            let cls = py.get_type::<KrakenDataClientConfig>();
            let none = py.None();

            let args = (
                none.clone_ref(py),
                none.clone_ref(py),
                none.clone_ref(py),
                none.clone_ref(py),
                none.clone_ref(py),
                none.clone_ref(py),
                none.clone_ref(py),
                none.clone_ref(py),
                true,
                "http://proxy.example:8080",
            );

            let config = cls
                .call1(args)
                .unwrap_or_else(|e| panic!("construct {}: {e}", cls.name().unwrap()))
                .extract::<KrakenDataClientConfig>()
                .expect("extract KrakenDataClientConfig");

            assert!(config.has_proxy_url());
            assert!(config.validate_l3_checksum);
            assert_eq!(
                config.validate_l2_checksum,
                KrakenDataClientConfig::default().validate_l2_checksum
            );
        });
    }
}
