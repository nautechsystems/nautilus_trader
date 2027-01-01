// -------------------------------------------------------------------------------------------------
//  Copyright (C) 2015-2027 Nautech Systems Pty Ltd. All rights reserved.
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

//! Configuration structures for the Deribit adapter.

use nautilus_common::config::{ConfigError, ConfigResult, check_unique_values};
#[cfg(test)]
use nautilus_core::string::secret::REDACTED;
use nautilus_core::string::secret::SecretString;
use nautilus_live::book::DEFAULT_BOOK_SNAPSHOT_TIMEOUT_SECS;
use nautilus_model::identifiers::{AccountId, InstrumentId};
use nautilus_network::websocket::TransportBackend;
use serde::{Deserialize, Serialize};

use crate::{
    common::{
        consts::{DERIBIT_VENUE, DERIBIT_WS_HEARTBEAT_SECS},
        credential::credential_env_vars,
        enums::DeribitEnvironment,
        urls::{get_http_base_url, get_ws_url},
    },
    http::models::DeribitProductType,
};

fn validate_load_ids(load_ids: Option<&[InstrumentId]>) -> ConfigResult<()> {
    let Some(load_ids) = load_ids else {
        return Ok(());
    };

    check_unique_values("load_ids", load_ids)?;

    for instrument_id in load_ids {
        if instrument_id.venue != *DERIBIT_VENUE {
            return Err(ConfigError::invalid_value(
                "load_ids",
                format!("{instrument_id} is not a DERIBIT instrument"),
            ));
        }
    }

    Ok(())
}

pub(crate) fn validate_heartbeat_interval(interval: u64) -> ConfigResult<()> {
    const MIN_SECS: u64 = 10;
    const MAX_SECS: u64 = 300;

    if !(MIN_SECS..=MAX_SECS).contains(&interval) {
        return Err(ConfigError::range(
            "heartbeat_interval_secs",
            format!("must be in range [{MIN_SECS}, {MAX_SECS}] seconds, was {interval} seconds"),
        ));
    }

    Ok(())
}

/// Configuration for the Deribit data client.
#[derive(Clone, Debug, Serialize, Deserialize, bon::Builder)]
#[serde(default, deny_unknown_fields)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.adapters.deribit", from_py_object)
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.adapters.deribit")
)]
pub struct DeribitDataClientConfig {
    /// Optional API key for authenticated endpoints.
    pub api_key: Option<SecretString>,
    /// Optional API secret for authenticated endpoints.
    pub api_secret: Option<SecretString>,
    /// Product types to load (e.g., Future, Option, Spot).
    #[builder(default = vec![DeribitProductType::Future])]
    pub product_types: Vec<DeribitProductType>,
    /// The Deribit environment (mainnet or testnet).
    #[builder(default)]
    pub environment: DeribitEnvironment,
    /// Optional override for the HTTP base URL.
    pub base_url_http: Option<String>,
    /// Optional override for the WebSocket URL.
    pub base_url_ws: Option<String>,
    /// Optional proxy URL for HTTP and WebSocket transports.
    pub proxy_url: Option<SecretString>,
    /// HTTP timeout in seconds.
    #[builder(default = 60)]
    pub http_timeout_secs: u64,
    /// Maximum retry attempts for requests.
    #[builder(default = 3)]
    pub max_retries: u32,
    /// Initial retry delay in milliseconds.
    #[builder(default = 1_000)]
    pub retry_delay_initial_ms: u64,
    /// Maximum retry delay in milliseconds.
    #[builder(default = 10_000)]
    pub retry_delay_max_ms: u64,
    /// WebSocket heartbeat interval in seconds, in the range [10, 300].
    #[builder(default = DERIBIT_WS_HEARTBEAT_SECS)]
    pub heartbeat_interval_secs: u64,
    /// Optional WebSocket authentication timeout (seconds), defaulting to
    /// `AUTHENTICATION_TIMEOUT_SECS` when unset.
    pub auth_timeout_secs: Option<u64>,
    /// Interval in minutes for refreshing instruments of the configured product types.
    /// A zero value disables periodic refresh.
    #[builder(default = 60)]
    pub update_instruments_interval_mins: u64,
    /// If `true`, subscribes for uncached instruments lazy-load via HTTP; otherwise fail fast.
    #[builder(default = false)]
    pub auto_load_missing_instruments: bool,
    /// WebSocket transport backend (defaults to `Tungstenite`).
    #[builder(default)]
    pub transport_backend: TransportBackend,
    /// Extra instruments to load on connect.
    ///
    /// `None` or empty adds none. Set the same value on the execution client. That client uses
    /// the value as the reconciliation scope.
    pub load_ids: Option<Vec<InstrumentId>>,
    /// Maximum wait for an initial, post-reconnect, or recovery book snapshot, in seconds.
    /// A zero value disables snapshot deadlines.
    #[builder(default = DEFAULT_BOOK_SNAPSHOT_TIMEOUT_SECS)]
    pub book_snapshot_timeout_secs: u64,
    /// Maximum receive age of accepted book frames before recovery, in seconds.
    /// A zero value disables stale book recovery.
    #[builder(default = 120)]
    pub book_stale_threshold_secs: u64,
}

#[cfg(feature = "python")]
nautilus_core::impl_pyo3_config_getters!(DeribitDataClientConfig {
    product_types: Vec<DeribitProductType>,
    environment: DeribitEnvironment,
    base_url_http: Option<String>,
    base_url_ws: Option<String>,
    http_timeout_secs: u64,
    max_retries: u32,
    retry_delay_initial_ms: u64,
    retry_delay_max_ms: u64,
    heartbeat_interval_secs: u64,
    auth_timeout_secs: Option<u64>,
    update_instruments_interval_mins: u64,
    auto_load_missing_instruments: bool,
    transport_backend: TransportBackend,
    load_ids: Option<Vec<InstrumentId>>,
    book_snapshot_timeout_secs: u64,
    book_stale_threshold_secs: u64,
});

impl Default for DeribitDataClientConfig {
    fn default() -> Self {
        Self::builder().build()
    }
}

impl DeribitDataClientConfig {
    /// Creates a new configuration with default settings.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Validates the heartbeat interval, product types, and instrument IDs.
    ///
    /// # Errors
    ///
    /// Returns an error if the heartbeat interval is outside [10, 300] seconds, a product type
    /// or instrument ID is repeated, or an instrument ID belongs to another venue.
    pub fn validate(&self) -> ConfigResult<()> {
        check_unique_values("product_types", &self.product_types)?;
        validate_load_ids(self.load_ids.as_deref())?;
        validate_heartbeat_interval(self.heartbeat_interval_secs)
    }

    /// Returns `true` when API credentials are available (in config or env vars).
    #[must_use]
    pub fn has_api_credentials(&self) -> bool {
        let (key_env, secret_env) = credential_env_vars(self.environment);
        let has_key = self.api_key.is_some() || std::env::var(key_env).is_ok();
        let has_secret = self.api_secret.is_some() || std::env::var(secret_env).is_ok();
        has_key && has_secret
    }

    /// Returns the HTTP base URL, falling back to the default when unset.
    #[must_use]
    pub fn http_base_url(&self) -> String {
        self.base_url_http
            .clone()
            .unwrap_or_else(|| get_http_base_url(self.environment).to_string())
    }

    /// Returns the WebSocket URL, respecting the environment and overrides.
    #[must_use]
    pub fn ws_url(&self) -> String {
        self.base_url_ws
            .clone()
            .unwrap_or_else(|| get_ws_url(self.environment).to_string())
    }
}

/// Configuration for the Deribit execution client.
#[derive(Clone, Debug, Serialize, Deserialize, bon::Builder)]
#[serde(default, deny_unknown_fields)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.adapters.deribit", from_py_object)
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.adapters.deribit")
)]
pub struct DeribitExecutionClientConfig {
    /// The account ID for this client.
    #[builder(default = AccountId::from("DERIBIT-001"))]
    pub account_id: AccountId,
    /// Optional API key for authenticated endpoints.
    pub api_key: Option<SecretString>,
    /// Optional API secret for authenticated endpoints.
    pub api_secret: Option<SecretString>,
    /// Product types to load (e.g., Future, Option, Spot).
    #[builder(default = vec![DeribitProductType::Future])]
    pub product_types: Vec<DeribitProductType>,
    /// The Deribit environment (mainnet or testnet).
    #[builder(default)]
    pub environment: DeribitEnvironment,
    /// Optional override for the HTTP base URL.
    pub base_url_http: Option<String>,
    /// Optional override for the WebSocket URL.
    pub base_url_ws: Option<String>,
    /// Optional proxy URL for HTTP and WebSocket transports.
    pub proxy_url: Option<SecretString>,
    /// HTTP timeout in seconds.
    #[builder(default = 60)]
    pub http_timeout_secs: u64,
    /// Maximum retry attempts for requests.
    #[builder(default = 3)]
    pub max_retries: u32,
    /// Initial retry delay in milliseconds.
    #[builder(default = 1_000)]
    pub retry_delay_initial_ms: u64,
    /// Maximum retry delay in milliseconds.
    #[builder(default = 10_000)]
    pub retry_delay_max_ms: u64,
    /// Optional WebSocket authentication timeout (seconds), defaulting to
    /// `AUTHENTICATION_TIMEOUT_SECS` when unset.
    pub auth_timeout_secs: Option<u64>,
    /// WebSocket transport backend (defaults to `Tungstenite`).
    #[builder(default)]
    pub transport_backend: TransportBackend,
    /// Instruments this node loads during connect and reconciles.
    ///
    /// `None` or empty means every instrument is in scope. A non-empty set is the only
    /// reconciliation scope. Set the same value on the data and execution clients, and set
    /// `reconciliation_instrument_ids` to that set so continuous checks do not treat an omitted
    /// position as flat.
    pub load_ids: Option<Vec<InstrumentId>>,
}

#[cfg(feature = "python")]
nautilus_core::impl_pyo3_config_getters!(DeribitExecutionClientConfig {
    account_id: AccountId,
    product_types: Vec<DeribitProductType>,
    environment: DeribitEnvironment,
    base_url_http: Option<String>,
    base_url_ws: Option<String>,
    http_timeout_secs: u64,
    max_retries: u32,
    retry_delay_initial_ms: u64,
    retry_delay_max_ms: u64,
    auth_timeout_secs: Option<u64>,
    transport_backend: TransportBackend,
    load_ids: Option<Vec<InstrumentId>>,
});

impl Default for DeribitExecutionClientConfig {
    fn default() -> Self {
        Self::builder().build()
    }
}

impl DeribitExecutionClientConfig {
    /// Validates that configured selections contain no duplicates.
    ///
    /// # Errors
    ///
    /// Returns an error if `product_types` or `load_ids` repeats a value, or a `load_ids` entry
    /// is not a DERIBIT instrument.
    pub fn validate(&self) -> ConfigResult<()> {
        check_unique_values("product_types", &self.product_types)?;
        validate_load_ids(self.load_ids.as_deref())
    }

    /// Returns `true` when API credentials are available (in config or env vars).
    #[must_use]
    pub fn has_api_credentials(&self) -> bool {
        let (key_env, secret_env) = credential_env_vars(self.environment);
        let has_key = self.api_key.is_some() || std::env::var(key_env).is_ok();
        let has_secret = self.api_secret.is_some() || std::env::var(secret_env).is_ok();
        has_key && has_secret
    }

    /// Returns the HTTP base URL, falling back to the default when unset.
    #[must_use]
    pub fn http_base_url(&self) -> String {
        self.base_url_http
            .clone()
            .unwrap_or_else(|| get_http_base_url(self.environment).to_string())
    }

    /// Returns the WebSocket URL, respecting the environment and overrides.
    #[must_use]
    pub fn ws_url(&self) -> String {
        self.base_url_ws
            .clone()
            .unwrap_or_else(|| get_ws_url(self.environment).to_string())
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, rc::Rc};

    use nautilus_common::{cache::Cache, config::ConfigError};
    use nautilus_live::ExecutionClientCore;
    use nautilus_model::{
        enums::{AccountType, OmsType},
        identifiers::{ClientId, TraderId, Venue},
    };
    use rstest::rstest;

    use super::*;
    use crate::{data::DeribitDataClient, execution::DeribitExecutionClient};

    #[rstest]
    #[case::zero(0)]
    #[case::below_minimum(9)]
    #[case::above_maximum(301)]
    fn test_data_config_rejects_invalid_heartbeat_interval(#[case] interval: u64) {
        let config = DeribitDataClientConfig::builder()
            .heartbeat_interval_secs(interval)
            .build();
        let expected = ConfigError::range(
            "heartbeat_interval_secs",
            format!("must be in range [10, 300] seconds, was {interval} seconds"),
        );

        assert_eq!(config.validate(), Err(expected.clone()));

        let error = DeribitDataClient::new(ClientId::from("DERIBIT"), config)
            .expect_err("invalid interval must fail before client setup");
        assert_eq!(error.downcast_ref::<ConfigError>(), Some(&expected));
    }

    #[rstest]
    #[case::minimum(10)]
    #[case::maximum(300)]
    fn test_data_config_accepts_heartbeat_interval_boundary(#[case] interval: u64) {
        let config = DeribitDataClientConfig::builder()
            .heartbeat_interval_secs(interval)
            .build();

        assert_eq!(config.validate(), Ok(()));
    }

    #[rstest]
    fn test_data_client_rejects_duplicate_types() {
        let config = DeribitDataClientConfig {
            product_types: vec![DeribitProductType::Future, DeribitProductType::Future],
            ..Default::default()
        };

        let error = DeribitDataClient::new(ClientId::from("DERIBIT"), config)
            .expect_err("duplicate config must fail before client setup");

        assert_eq!(
            error.downcast_ref::<ConfigError>(),
            Some(&ConfigError::duplicate("product_types", None)),
        );
    }

    #[rstest]
    #[case::empty(vec![], false)]
    #[case::distinct(vec![DeribitProductType::Option, DeribitProductType::Future], false)]
    #[case::adjacent(vec![DeribitProductType::Future, DeribitProductType::Future], true)]
    #[case::separated(vec![DeribitProductType::Future, DeribitProductType::Option, DeribitProductType::Future], true)]
    fn test_config_duplicate_types(
        #[case] values: Vec<DeribitProductType>,
        #[case] duplicate: bool,
    ) {
        let data = DeribitDataClientConfig {
            product_types: values.clone(),
            ..Default::default()
        };

        let execution = DeribitExecutionClientConfig {
            product_types: values.clone(),
            ..Default::default()
        };

        let expected = if duplicate {
            Err(ConfigError::duplicate("product_types", None))
        } else {
            Ok(())
        };

        let data_result = data.validate();
        let execution_result = execution.validate();

        assert_eq!(data_result, expected);
        assert_eq!(execution_result, expected);
        assert_eq!(data.product_types, values);
        assert_eq!(execution.product_types, values);
    }

    #[rstest]
    fn test_config_debug_redacts_credentials() {
        let data = DeribitDataClientConfig {
            api_key: Some("data-api-key".into()),
            api_secret: Some("data-api-secret".into()),
            proxy_url: Some("http://user:data-proxy@localhost".into()),
            ..Default::default()
        };

        let execution = DeribitExecutionClientConfig {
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
    fn test_default_config() {
        let config = DeribitDataClientConfig::default();
        assert_eq!(config.environment, DeribitEnvironment::Mainnet);
        assert_eq!(config.product_types.len(), 1);
        assert_eq!(config.http_timeout_secs, 60);
        assert_eq!(config.book_snapshot_timeout_secs, 10);
        assert_eq!(config.book_stale_threshold_secs, 120);
    }

    #[rstest]
    fn test_book_timers_deserialize_with_defaults() {
        let mut value = serde_json::to_value(DeribitDataClientConfig::default())
            .expect("default config serializes");
        let object = value.as_object_mut().expect("config is an object");
        object.remove("book_snapshot_timeout_secs");
        object.remove("book_stale_threshold_secs");

        let config: DeribitDataClientConfig =
            serde_json::from_value(value).expect("legacy config deserializes");

        assert_eq!(config.book_snapshot_timeout_secs, 10);
        assert_eq!(config.book_stale_threshold_secs, 120);
    }

    #[rstest]
    fn test_http_base_url_default() {
        let config = DeribitDataClientConfig::default();
        assert_eq!(config.http_base_url(), "https://www.deribit.com");
    }

    #[rstest]
    fn test_http_base_url_testnet() {
        let config = DeribitDataClientConfig {
            environment: DeribitEnvironment::Testnet,
            ..Default::default()
        };

        assert_eq!(config.http_base_url(), "https://test.deribit.com");
    }

    #[rstest]
    fn test_ws_url_default() {
        let config = DeribitDataClientConfig::default();
        assert_eq!(config.ws_url(), "wss://www.deribit.com/ws/api/v2");
    }

    #[rstest]
    fn test_ws_url_testnet() {
        let config = DeribitDataClientConfig {
            environment: DeribitEnvironment::Testnet,
            ..Default::default()
        };

        assert_eq!(config.ws_url(), "wss://test.deribit.com/ws/api/v2");
    }

    #[rstest]
    fn test_load_ids_reject_duplicates_and_other_venues() {
        let duplicate = DeribitExecutionClientConfig {
            load_ids: Some(vec![
                InstrumentId::from("BTC-PERPETUAL.DERIBIT"),
                InstrumentId::from("BTC-PERPETUAL.DERIBIT"),
            ]),
            ..Default::default()
        };

        let other_venue = DeribitDataClientConfig {
            load_ids: Some(vec![InstrumentId::from("BTC-PERPETUAL.BINANCE")]),
            ..Default::default()
        };

        assert_eq!(
            duplicate.validate(),
            Err(ConfigError::duplicate("load_ids", None)),
        );
        assert_eq!(
            other_venue.validate().expect_err("other venue").to_string(),
            ConfigError::invalid_value(
                "load_ids",
                "BTC-PERPETUAL.BINANCE is not a DERIBIT instrument",
            )
            .to_string(),
        );
    }

    #[rstest]
    fn test_has_api_credentials_in_config() {
        let config = DeribitDataClientConfig {
            api_key: Some("test_key".into()),
            api_secret: Some("test_secret".into()),
            ..Default::default()
        };

        assert!(config.has_api_credentials());
    }

    #[rstest]
    fn test_data_config_toml_minimal() {
        let config: DeribitDataClientConfig = toml::from_str(
            r#"
environment = "testnet"
product_types = ["future", "option"]
heartbeat_interval_secs = 15
auto_load_missing_instruments = true
"#,
        )
        .unwrap();

        assert_eq!(config.environment, DeribitEnvironment::Testnet);
        assert_eq!(
            config.product_types,
            vec![DeribitProductType::Future, DeribitProductType::Option]
        );
        assert_eq!(config.heartbeat_interval_secs, 15);
        assert!(config.auto_load_missing_instruments);
    }

    #[rstest]
    fn test_exec_config_toml_empty_uses_defaults() {
        let config: DeribitExecutionClientConfig = toml::from_str("").unwrap();
        let expected = DeribitExecutionClientConfig::default();
        assert_eq!(config.account_id, expected.account_id);
        assert_eq!(config.environment, expected.environment);
        assert_eq!(config.product_types, expected.product_types);
        assert_eq!(config.http_timeout_secs, expected.http_timeout_secs);
        assert_eq!(config.max_retries, expected.max_retries);
        assert_eq!(config.transport_backend, expected.transport_backend);
    }

    #[rstest]
    fn test_execution_client_rejects_duplicate_types() {
        let core = ExecutionClientCore::new(
            TraderId::from("TESTER-001"),
            ClientId::from("DERIBIT"),
            Venue::from("DERIBIT"),
            OmsType::Netting,
            AccountId::from("DERIBIT-001"),
            AccountType::Margin,
            None,
            Rc::new(RefCell::new(Cache::default())),
        );

        let config = DeribitExecutionClientConfig {
            product_types: vec![DeribitProductType::Future, DeribitProductType::Future],
            ..Default::default()
        };

        let error = DeribitExecutionClient::new(core, config)
            .expect_err("duplicate config must fail before credentials or client setup");

        assert_eq!(
            error.downcast_ref::<ConfigError>(),
            Some(&ConfigError::duplicate("product_types", None))
        );
    }
}
