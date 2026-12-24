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

//! Configuration structures for the Coinbase adapter.

#[cfg(test)]
use nautilus_core::string::secret::REDACTED;
use nautilus_core::string::secret::SecretString;
use nautilus_live::book::DEFAULT_BOOK_SNAPSHOT_TIMEOUT_SECS;
use nautilus_model::{enums::AccountType, identifiers::AccountId};
use nautilus_network::websocket::TransportBackend;
use serde::{Deserialize, Serialize};

use crate::common::{
    enums::{CoinbaseEnvironment, CoinbaseMarginType},
    urls,
};

/// Configuration for the Coinbase data client.
///
/// Market data requests use public endpoints without authentication.
#[derive(Clone, Debug, Serialize, Deserialize, bon::Builder)]
#[serde(default, deny_unknown_fields)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.adapters.coinbase", from_py_object)
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.adapters.coinbase")
)]
pub struct CoinbaseDataClientConfig {
    /// CDP API key name (falls back to `COINBASE_API_KEY` env var).
    pub api_key: Option<SecretString>,
    /// CDP API secret in PEM format (falls back to `COINBASE_API_SECRET` env var).
    pub api_secret: Option<SecretString>,
    /// The Coinbase environment to connect to.
    #[builder(default)]
    pub environment: CoinbaseEnvironment,
    /// Override for the REST API base URL.
    pub base_url_rest: Option<String>,
    /// Override for the WebSocket market data URL.
    pub base_url_ws: Option<String>,
    /// Optional proxy URL for HTTP and WebSocket transports.
    pub proxy_url: Option<SecretString>,
    /// Timeout for each HTTP attempt, in seconds. Must be positive.
    #[builder(default = 10)]
    pub http_timeout_secs: u64,
    /// WebSocket timeout in seconds.
    #[builder(default = 30)]
    pub ws_timeout_secs: u64,
    /// Interval for refreshing instruments in minutes.
    #[builder(default = 60)]
    pub update_instruments_interval_mins: u64,
    /// Seconds between REST polls for derivatives-only data streams
    /// (`IndexPriceUpdate`, `FundingRateUpdate`) using public `/market/products/{id}`.
    /// The spot and US derivatives WebSocket channels do not publish these streams.
    #[builder(default = 15)]
    pub derivatives_poll_interval_secs: u64,
    /// Maximum time to wait for an initial, post-reconnect, or recovery order book
    /// snapshot in seconds. Set to 0 to disable snapshot deadlines.
    #[builder(default = DEFAULT_BOOK_SNAPSHOT_TIMEOUT_SECS)]
    pub book_snapshot_timeout_secs: u64,
    /// WebSocket transport backend (defaults to `Sockudo`).
    #[builder(default)]
    pub transport_backend: TransportBackend,
}

#[cfg(feature = "python")]
nautilus_core::impl_pyo3_config_getters!(CoinbaseDataClientConfig {
    environment: CoinbaseEnvironment,
    base_url_rest: Option<String>,
    base_url_ws: Option<String>,
    http_timeout_secs: u64,
    ws_timeout_secs: u64,
    update_instruments_interval_mins: u64,
    derivatives_poll_interval_secs: u64,
    book_snapshot_timeout_secs: u64,
    transport_backend: TransportBackend,
});

impl Default for CoinbaseDataClientConfig {
    fn default() -> Self {
        Self::builder().build()
    }
}

impl CoinbaseDataClientConfig {
    /// Creates a new configuration with default settings.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns true when credentials are populated and non-empty.
    #[must_use]
    pub fn has_credentials(&self) -> bool {
        self.api_key
            .as_ref()
            .map(SecretString::expose_secret)
            .is_some_and(|s| !s.trim().is_empty())
            && self
                .api_secret
                .as_ref()
                .map(SecretString::expose_secret)
                .is_some_and(|s| !s.trim().is_empty())
    }

    /// Returns the REST API base URL, respecting environment and overrides.
    #[must_use]
    pub fn rest_url(&self) -> String {
        self.base_url_rest
            .clone()
            .unwrap_or_else(|| urls::rest_url(self.environment).to_string())
    }

    /// Returns the WebSocket market data URL, respecting environment and overrides.
    #[must_use]
    pub fn ws_url(&self) -> String {
        self.base_url_ws
            .clone()
            .unwrap_or_else(|| urls::ws_url(self.environment).to_string())
    }
}

/// Configuration for the Coinbase execution client.
///
/// The client validates both retry delays even when `max_retries` is 0.
#[derive(Clone, Debug, Serialize, Deserialize, bon::Builder)]
#[serde(default, deny_unknown_fields)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.adapters.coinbase", from_py_object)
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.adapters.coinbase")
)]
pub struct CoinbaseExecutionClientConfig {
    /// Nautilus account identifier (defaults to `COINBASE-001`).
    #[builder(default = AccountId::from("COINBASE-001"))]
    pub account_id: AccountId,
    /// CDP API key name (falls back to `COINBASE_API_KEY` env var).
    pub api_key: Option<SecretString>,
    /// CDP API secret in PEM format (falls back to `COINBASE_API_SECRET` env var).
    pub api_secret: Option<SecretString>,
    /// Environment to connect to.
    #[builder(default)]
    pub environment: CoinbaseEnvironment,
    /// Optional override for the REST API base URL.
    pub base_url_rest: Option<String>,
    /// Optional override for the WebSocket user data URL.
    pub base_url_ws: Option<String>,
    /// Optional proxy URL for HTTP and WebSocket transports.
    pub proxy_url: Option<SecretString>,
    /// Timeout for each HTTP attempt, in seconds. Must be positive.
    #[builder(default = 10)]
    pub http_timeout_secs: u64,
    /// Maximum adapter retries for HTTP GET and DELETE requests. Set to 0 to disable these retries.
    #[builder(default = 3)]
    pub max_retries: u32,
    /// Initial retry delay in milliseconds. Must be positive.
    #[builder(default = 100)]
    pub retry_delay_initial_ms: u64,
    /// Maximum HTTP retry delay and recovery polling interval, in milliseconds.
    /// Must be at least `retry_delay_initial_ms` and at most 18,446,744,073,709.
    /// Recovery polls continue while connected.
    #[builder(default = 5000)]
    pub retry_delay_max_ms: u64,
    /// Selects the execution scope: `Cash` for spot, `Margin` for CFM
    /// derivatives. `CoinbaseExecutionClientFactory` rejects other values.
    #[builder(default = AccountType::Cash)]
    pub account_type: AccountType,
    /// Optional default margin type applied to derivatives orders. Ignored on
    /// Cash accounts.
    pub default_margin_type: Option<CoinbaseMarginType>,
    /// Optional default leverage applied to derivatives orders. Ignored on
    /// Cash accounts.
    pub default_leverage: Option<rust_decimal::Decimal>,
    /// Legacy portfolio UUID forwarded on create-order requests when set.
    /// Leave unset for CDP keys, which use the key's permissioned portfolio.
    pub retail_portfolio_id: Option<String>,
    /// WebSocket transport backend (defaults to `Sockudo`).
    #[builder(default)]
    pub transport_backend: TransportBackend,
}

#[cfg(feature = "python")]
nautilus_core::impl_pyo3_config_getters!(CoinbaseExecutionClientConfig {
    account_id: AccountId,
    environment: CoinbaseEnvironment,
    base_url_rest: Option<String>,
    base_url_ws: Option<String>,
    http_timeout_secs: u64,
    max_retries: u32,
    retry_delay_initial_ms: u64,
    retry_delay_max_ms: u64,
    account_type: AccountType,
    default_margin_type: Option<CoinbaseMarginType>,
    default_leverage: Option<rust_decimal::Decimal>,
    retail_portfolio_id: Option<String>,
    transport_backend: TransportBackend,
});

impl Default for CoinbaseExecutionClientConfig {
    fn default() -> Self {
        Self::builder().build()
    }
}

impl CoinbaseExecutionClientConfig {
    /// Creates a new configuration with default settings.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns true when credentials are populated and non-empty.
    #[must_use]
    pub fn has_credentials(&self) -> bool {
        self.api_key
            .as_ref()
            .map(SecretString::expose_secret)
            .is_some_and(|s| !s.trim().is_empty())
            && self
                .api_secret
                .as_ref()
                .map(SecretString::expose_secret)
                .is_some_and(|s| !s.trim().is_empty())
    }

    /// Returns the REST API base URL, respecting environment and overrides.
    #[must_use]
    pub fn rest_url(&self) -> String {
        self.base_url_rest
            .clone()
            .unwrap_or_else(|| urls::rest_url(self.environment).to_string())
    }

    /// Returns the WebSocket user data URL, respecting environment and overrides.
    #[must_use]
    pub fn ws_url(&self) -> String {
        self.base_url_ws
            .clone()
            .unwrap_or_else(|| urls::ws_user_url(self.environment).to_string())
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    #[rstest]
    fn test_config_debug_redacts_credentials() {
        let data = CoinbaseDataClientConfig {
            api_key: Some("data-api-key".into()),
            api_secret: Some("data-api-secret".into()),
            proxy_url: Some("http://user:data-proxy@localhost".into()),
            ..Default::default()
        };
        let execution = CoinbaseExecutionClientConfig {
            api_key: Some("exec-api-key".into()),
            api_secret: Some("exec-api-secret".into()),
            proxy_url: Some("http://user:exec-proxy@localhost".into()),
            ..Default::default()
        };

        let formatted = format!("{data:?} {execution:?}");

        assert_eq!(formatted.matches(REDACTED).count(), 6);

        for secret in [
            "data-api-key",
            "data-api-secret",
            "data-proxy",
            "exec-api-key",
            "exec-api-secret",
            "exec-proxy",
        ] {
            assert!(!formatted.contains(secret));
        }
    }

    #[rstest]
    fn test_data_config_defaults() {
        let config = CoinbaseDataClientConfig::default();
        assert_eq!(config.environment, CoinbaseEnvironment::Live);
        assert_eq!(config.http_timeout_secs, 10);
        assert_eq!(config.ws_timeout_secs, 30);
        assert_eq!(config.update_instruments_interval_mins, 60);
        assert_eq!(config.book_snapshot_timeout_secs, 10);
        assert!(!config.has_credentials());
    }

    #[rstest]
    fn test_data_config_has_credentials() {
        let config = CoinbaseDataClientConfig {
            api_key: Some("key".into()),
            api_secret: Some("secret".into()),
            ..CoinbaseDataClientConfig::default()
        };
        assert!(config.has_credentials());
    }

    #[rstest]
    fn test_data_config_empty_credentials() {
        let config = CoinbaseDataClientConfig {
            api_key: Some("  ".into()),
            api_secret: Some("secret".into()),
            ..CoinbaseDataClientConfig::default()
        };
        assert!(!config.has_credentials());
    }

    #[rstest]
    fn test_data_config_urls_live() {
        let config = CoinbaseDataClientConfig::default();
        assert!(config.rest_url().contains("api.coinbase.com"));
        assert!(config.ws_url().contains("advanced-trade-ws.coinbase.com"));
    }

    #[rstest]
    fn test_data_config_urls_sandbox() {
        let config = CoinbaseDataClientConfig {
            environment: CoinbaseEnvironment::Sandbox,
            ..CoinbaseDataClientConfig::default()
        };
        assert!(config.rest_url().contains("sandbox"));
        assert!(config.ws_url().contains("sandbox"));
    }

    #[rstest]
    fn test_exec_config_defaults() {
        let config = CoinbaseExecutionClientConfig::default();
        assert_eq!(config.environment, CoinbaseEnvironment::Live);
        assert_eq!(config.http_timeout_secs, 10);
        assert_eq!(config.max_retries, 3);
    }

    #[rstest]
    fn test_exec_config_ws_url_uses_user_endpoint() {
        let config = CoinbaseExecutionClientConfig::default();
        assert!(config.ws_url().contains("user"));
    }

    #[rstest]
    fn test_data_config_toml_minimal() {
        let config: CoinbaseDataClientConfig = toml::from_str(
            r#"
environment = "Sandbox"
http_timeout_secs = 5
update_instruments_interval_mins = 30
derivatives_poll_interval_secs = 60
"#,
        )
        .unwrap();

        assert_eq!(config.environment, CoinbaseEnvironment::Sandbox);
        assert_eq!(config.http_timeout_secs, 5);
        assert_eq!(config.update_instruments_interval_mins, 30);
        assert_eq!(config.derivatives_poll_interval_secs, 60);
    }

    #[rstest]
    fn test_exec_config_toml_empty_uses_defaults() {
        let config: CoinbaseExecutionClientConfig = toml::from_str("").unwrap();
        let expected = CoinbaseExecutionClientConfig::default();

        assert_eq!(config.environment, expected.environment);
        assert_eq!(config.http_timeout_secs, expected.http_timeout_secs);
        assert_eq!(config.max_retries, expected.max_retries);
        assert_eq!(config.account_type, expected.account_type);
        assert_eq!(config.transport_backend, expected.transport_backend);
    }
}
