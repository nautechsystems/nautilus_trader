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

//! Configuration structures for the Bybit adapter.

use std::{collections::HashMap, fmt::Debug};

use nautilus_common::config::{
    ConfigError, ConfigResult, check_non_empty_field, check_range, check_unique_values,
};
#[cfg(test)]
use nautilus_core::string::secret::REDACTED;
use nautilus_core::string::secret::SecretString;
use nautilus_live::book::DEFAULT_BOOK_SNAPSHOT_TIMEOUT_SECS;
use nautilus_model::identifiers::{AccountId, InstrumentId};
use nautilus_network::{http::Url, websocket::TransportBackend};
use serde::{Deserialize, Serialize};

use crate::common::{
    consts::BYBIT_VENUE,
    credential::credential_env_vars,
    enums::{
        BybitEnvironment, BybitMarginMode, BybitOrderSmpType, BybitPositionMode, BybitProductType,
    },
    parse::deserialize_optional_smp_type,
    urls::{
        STREAM_MAINNET, STREAM_TESTNET, WS_PUBLIC_PATH, bybit_http_base_url, bybit_ws_private_url,
        bybit_ws_public_url, bybit_ws_trade_url, diagnostic_origin,
    },
};

/// Configuration for the Bybit live data client.
#[derive(Clone, Serialize, Deserialize, bon::Builder)]
#[serde(default, deny_unknown_fields)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.adapters.bybit", from_py_object)
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.adapters.bybit")
)]
pub struct BybitDataClientConfig {
    /// API key.
    ///
    /// When omitted, the client loads `BYBIT_API_KEY`, `BYBIT_DEMO_API_KEY`, or
    /// `BYBIT_TESTNET_API_KEY` for the selected [`BybitEnvironment`]. An explicit
    /// value takes precedence. Public market-data requests stay unsigned.
    pub api_key: Option<SecretString>,
    /// API secret.
    ///
    /// When omitted, the client loads `BYBIT_API_SECRET`, `BYBIT_DEMO_API_SECRET`,
    /// or `BYBIT_TESTNET_API_SECRET` for the selected [`BybitEnvironment`]. An
    /// explicit value takes precedence. A missing key or secret leaves the client
    /// without credentials.
    pub api_secret: Option<SecretString>,
    /// Product types to subscribe to (e.g., Linear, Spot, Inverse, Option).
    #[builder(default = vec![BybitProductType::Linear])]
    pub product_types: Vec<BybitProductType>,
    /// Environment selection (Mainnet, Testnet, Demo).
    #[builder(default = BybitEnvironment::Mainnet)]
    pub environment: BybitEnvironment,
    /// Optional override for the REST base URL.
    pub base_url_http: Option<String>,
    /// Optional override for the public WebSocket URL.
    pub base_url_ws_public: Option<String>,
    /// Optional private WebSocket URL. The data client ignores this field.
    pub base_url_ws_private: Option<String>,
    /// Optional proxy URL for HTTP and WebSocket transports.
    pub proxy_url: Option<SecretString>,
    /// REST timeout in seconds.
    #[builder(default = 60)]
    pub http_timeout_secs: u64,
    /// Maximum retry attempts for REST reads.
    #[builder(default = 3)]
    pub max_retries: u32,
    /// Initial retry backoff for REST reads, in milliseconds.
    #[builder(default = 1_000)]
    pub retry_delay_initial_ms: u64,
    /// Maximum retry backoff for REST reads, in milliseconds.
    #[builder(default = 10_000)]
    pub retry_delay_max_ms: u64,
    /// Heartbeat interval in seconds for WebSocket clients.
    #[builder(default = 20)]
    pub heartbeat_interval_secs: u64,
    /// Receive window in milliseconds for signed requests.
    #[builder(default = 5_000)]
    pub recv_window_ms: u64,
    /// Interval in minutes for instrument refresh from REST.
    /// When `None`, instrument refresh is disabled.
    pub update_instruments_interval_mins: Option<u64>,
    /// Interval in seconds for polling instrument definitions and status changes from REST.
    /// When `None`, instrument/status polling is disabled.
    pub instrument_poll_interval_secs: Option<u64>,
    /// Maximum time to wait for an initial, post-reconnect, or recovery order book
    /// snapshot in seconds. Set to 0 to disable.
    #[builder(default = DEFAULT_BOOK_SNAPSHOT_TIMEOUT_SECS)]
    pub book_snapshot_timeout_secs: u64,
    /// WebSocket transport backend (defaults to `Sockudo`).
    #[builder(default)]
    pub transport_backend: TransportBackend,
    /// Whether bar timestamps use the close time instead of the open time.
    #[builder(default = true)]
    pub bars_timestamp_on_close: bool,
}

pub(crate) fn diagnostic_credential(
    explicit: Option<&SecretString>,
    env_var: &str,
) -> Option<SecretString> {
    if let Some(value) = explicit {
        return Some(value.clone());
    }

    std::env::var(env_var).ok().map(SecretString::from)
}

impl Debug for BybitDataClientConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (key_var, secret_var) = credential_env_vars(self.environment);
        let api_key = diagnostic_credential(self.api_key.as_ref(), key_var);
        let api_secret = diagnostic_credential(self.api_secret.as_ref(), secret_var);
        let api_key = api_key.as_ref().map(SecretString::expose_secret);
        let api_secret = api_secret.as_ref().map(SecretString::expose_secret);
        f.debug_struct(stringify!(BybitDataClientConfig))
            .field("api_key", &self.api_key)
            .field("api_secret", &self.api_secret)
            .field("product_types", &self.product_types)
            .field("environment", &self.environment)
            .field(
                "base_url_http",
                &self
                    .base_url_http
                    .as_deref()
                    .map(|url| diagnostic_origin(url, api_key, api_secret)),
            )
            .field(
                "base_url_ws_public",
                &self
                    .base_url_ws_public
                    .as_deref()
                    .map(|url| diagnostic_origin(url, api_key, api_secret)),
            )
            .field(
                "base_url_ws_private",
                &self
                    .base_url_ws_private
                    .as_deref()
                    .map(|url| diagnostic_origin(url, api_key, api_secret)),
            )
            .field("proxy_url", &self.proxy_url)
            .field("http_timeout_secs", &self.http_timeout_secs)
            .field("max_retries", &self.max_retries)
            .field("retry_delay_initial_ms", &self.retry_delay_initial_ms)
            .field("retry_delay_max_ms", &self.retry_delay_max_ms)
            .field("heartbeat_interval_secs", &self.heartbeat_interval_secs)
            .field("recv_window_ms", &self.recv_window_ms)
            .field(
                "update_instruments_interval_mins",
                &self.update_instruments_interval_mins,
            )
            .field(
                "instrument_poll_interval_secs",
                &self.instrument_poll_interval_secs,
            )
            .field(
                "book_snapshot_timeout_secs",
                &self.book_snapshot_timeout_secs,
            )
            .field("transport_backend", &self.transport_backend)
            .field("bars_timestamp_on_close", &self.bars_timestamp_on_close)
            .finish()
    }
}

#[cfg(feature = "python")]
nautilus_core::impl_pyo3_config_getters!(BybitDataClientConfig {
    product_types: Vec<BybitProductType>,
    environment: BybitEnvironment,
    base_url_http: Option<String>,
    base_url_ws_public: Option<String>,
    base_url_ws_private: Option<String>,
    http_timeout_secs: u64,
    max_retries: u32,
    retry_delay_initial_ms: u64,
    retry_delay_max_ms: u64,
    heartbeat_interval_secs: u64,
    recv_window_ms: u64,
    update_instruments_interval_mins: Option<u64>,
    book_snapshot_timeout_secs: u64,
    transport_backend: TransportBackend,
    bars_timestamp_on_close: bool,
});

impl Default for BybitDataClientConfig {
    fn default() -> Self {
        Self {
            update_instruments_interval_mins: Some(60),
            instrument_poll_interval_secs: Some(60),
            ..Self::builder().build()
        }
    }
}

impl BybitDataClientConfig {
    /// Creates a configuration with default values.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Validates product selections, transport settings, and endpoint overrides.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - `product_types` repeats a value.
    /// - `http_timeout_secs`, `retry_delay_initial_ms`, or `heartbeat_interval_secs` is zero.
    /// - `retry_delay_max_ms` is below `retry_delay_initial_ms`.
    /// - `proxy_url` or an endpoint override in use is blank.
    /// - An official endpoint in use conflicts with the environment, transport, WebSocket route,
    ///   or product selection.
    pub fn validate(&self) -> ConfigResult<()> {
        check_unique_values("product_types", &self.product_types)?;
        validate_http_timeout(self.http_timeout_secs)?;
        validate_retry_delays(self.retry_delay_initial_ms, self.retry_delay_max_ms)?;
        validate_heartbeat_interval(self.heartbeat_interval_secs)?;
        validate_proxy_url(self.proxy_url.as_ref())?;
        validate_endpoint(
            self.base_url_http.as_deref(),
            self.environment,
            Endpoint::Http,
        )?;
        validate_endpoint(
            self.base_url_ws_public.as_deref(),
            self.environment,
            Endpoint::Public(self.effective_product_types()),
        )
    }

    pub(crate) fn effective_product_types(&self) -> &[BybitProductType] {
        if self.product_types.is_empty() {
            &[BybitProductType::Linear]
        } else {
            &self.product_types
        }
    }

    /// Returns `true` if both API key and secret fields are set.
    #[must_use]
    pub fn has_api_credentials(&self) -> bool {
        self.api_key.is_some() && self.api_secret.is_some()
    }

    /// Returns the REST base URL, considering overrides and environment.
    #[must_use]
    pub fn http_base_url(&self) -> String {
        self.base_url_http
            .clone()
            .unwrap_or_else(|| bybit_http_base_url(self.environment).to_string())
    }

    /// Returns the public WebSocket override, if set. The default serves the first
    /// configured product, or Linear when the product list is empty.
    #[must_use]
    pub fn ws_public_url(&self) -> String {
        self.ws_public_url_for(self.effective_product_types()[0])
    }

    /// Returns the public WebSocket URL for a specific product type.
    #[must_use]
    pub fn ws_public_url_for(&self, product_type: BybitProductType) -> String {
        self.base_url_ws_public
            .clone()
            .unwrap_or_else(|| bybit_ws_public_url(product_type, self.environment))
    }

    /// Returns the private WebSocket URL, considering overrides and environment.
    #[must_use]
    pub fn ws_private_url(&self) -> String {
        self.base_url_ws_private
            .clone()
            .unwrap_or_else(|| bybit_ws_private_url(self.environment).to_string())
    }

    /// Returns `true` when private WebSocket connection is required.
    #[must_use]
    pub fn requires_private_ws(&self) -> bool {
        self.has_api_credentials()
    }
}

/// Configuration for the Bybit live execution client.
#[derive(Clone, Serialize, Deserialize, bon::Builder)]
#[serde(default, deny_unknown_fields)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.adapters.bybit", from_py_object)
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.adapters.bybit")
)]
pub struct BybitExecutionClientConfig {
    /// API key for authenticated requests.
    pub api_key: Option<SecretString>,
    /// API secret for authenticated requests.
    pub api_secret: Option<SecretString>,
    /// Product types to support (e.g., Linear, Spot, Inverse, Option).
    #[builder(default = vec![BybitProductType::Linear])]
    pub product_types: Vec<BybitProductType>,
    /// Environment selection (Mainnet, Testnet, Demo).
    #[builder(default = BybitEnvironment::Mainnet)]
    pub environment: BybitEnvironment,
    /// Optional override for the REST base URL.
    pub base_url_http: Option<String>,
    /// Optional override for the private WebSocket URL.
    pub base_url_ws_private: Option<String>,
    /// Optional override for the trade WebSocket URL. Demo ignores this field.
    pub base_url_ws_trade: Option<String>,
    /// Optional proxy URL for HTTP and WebSocket transports.
    pub proxy_url: Option<SecretString>,
    /// REST timeout in seconds.
    #[builder(default = 60)]
    pub http_timeout_secs: u64,
    /// Maximum retry attempts for REST reads.
    #[builder(default = 3)]
    pub max_retries: u32,
    /// Initial REST read retry backoff, in milliseconds. Also the cancel-all polling interval.
    #[builder(default = 1_000)]
    pub retry_delay_initial_ms: u64,
    /// Maximum retry backoff for REST reads, in milliseconds.
    #[builder(default = 10_000)]
    pub retry_delay_max_ms: u64,
    /// Heartbeat interval in seconds for WebSocket clients.
    #[builder(default = 20)]
    pub heartbeat_interval_secs: u64,
    /// Optional WebSocket authentication wait timeout (seconds), defaulting to
    /// the client default when unset.
    pub auth_timeout_secs: Option<u64>,
    /// Receive window in milliseconds for signed requests.
    #[builder(default = 5_000)]
    pub recv_window_ms: u64,
    /// Optional account identifier to associate with the execution client.
    pub account_id: Option<AccountId>,
    /// Whether scoped execution-client SPOT position requests derive positions from wallet
    /// balances. The HTTP client rejects enabled unscoped SPOT requests because balances cannot be
    /// attributed to pairs. The execution client omits SPOT from bulk requests and reports its bulk
    /// coverage as unavailable.
    #[builder(default)]
    pub use_spot_position_reports: bool,
    /// Whether to automatically repay SPOT margin borrows after BUY orders tracked by
    /// this client and reported on the standard `execution` channel (not `execution.fast`)
    /// fully fill.
    #[builder(default)]
    pub auto_repay_spot_borrows: bool,
    /// Whether to subscribe to the lower-latency `execution.fast` channel instead of the
    /// standard `execution` channel. Fast fills derive commissions from cached account fee
    /// rates; derived values are not venue-authoritative. The client skips a fast fill whose
    /// commission it cannot derive. Demo mode and the Option product type do not support
    /// this option.
    #[builder(default)]
    pub use_ws_execution_fast: bool,
    /// Leverage configuration for futures (symbol -> leverage).
    pub futures_leverages: Option<HashMap<String, u32>>,
    /// Position mode configuration for symbols (symbol -> mode).
    pub position_mode: Option<HashMap<String, BybitPositionMode>>,
    /// Unified margin mode setting.
    pub margin_mode: Option<BybitMarginMode>,
    /// Self-match prevention type sent on every submitted order. The `smp_type` order parameter
    /// overrides it, and leaving both unset omits the field so the venue default applies.
    #[serde(deserialize_with = "deserialize_optional_smp_type")]
    pub smp_type: Option<BybitOrderSmpType>,
    /// WebSocket transport backend (defaults to `Sockudo`).
    #[builder(default)]
    pub transport_backend: TransportBackend,
    /// Instruments included in reconciliation. `None` or empty includes all configured product types.
    /// IDs must use the `BYBIT` venue, an uppercase symbol, and a configured product-type suffix.
    pub load_ids: Option<Vec<InstrumentId>>,
}

impl Debug for BybitExecutionClientConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (key_var, secret_var) = credential_env_vars(self.environment);
        let api_key = diagnostic_credential(self.api_key.as_ref(), key_var);
        let api_secret = diagnostic_credential(self.api_secret.as_ref(), secret_var);
        let api_key = api_key.as_ref().map(SecretString::expose_secret);
        let api_secret = api_secret.as_ref().map(SecretString::expose_secret);
        f.debug_struct(stringify!(BybitExecutionClientConfig))
            .field("api_key", &self.api_key)
            .field("api_secret", &self.api_secret)
            .field("product_types", &self.product_types)
            .field("environment", &self.environment)
            .field(
                "base_url_http",
                &self
                    .base_url_http
                    .as_deref()
                    .map(|url| diagnostic_origin(url, api_key, api_secret)),
            )
            .field(
                "base_url_ws_private",
                &self
                    .base_url_ws_private
                    .as_deref()
                    .map(|url| diagnostic_origin(url, api_key, api_secret)),
            )
            .field(
                "base_url_ws_trade",
                &self
                    .base_url_ws_trade
                    .as_deref()
                    .map(|url| diagnostic_origin(url, api_key, api_secret)),
            )
            .field("proxy_url", &self.proxy_url)
            .field("http_timeout_secs", &self.http_timeout_secs)
            .field("max_retries", &self.max_retries)
            .field("retry_delay_initial_ms", &self.retry_delay_initial_ms)
            .field("retry_delay_max_ms", &self.retry_delay_max_ms)
            .field("heartbeat_interval_secs", &self.heartbeat_interval_secs)
            .field("auth_timeout_secs", &self.auth_timeout_secs)
            .field("recv_window_ms", &self.recv_window_ms)
            .field("account_id", &self.account_id)
            .field("use_spot_position_reports", &self.use_spot_position_reports)
            .field("auto_repay_spot_borrows", &self.auto_repay_spot_borrows)
            .field("use_ws_execution_fast", &self.use_ws_execution_fast)
            .field("futures_leverages", &self.futures_leverages)
            .field("position_mode", &self.position_mode)
            .field("margin_mode", &self.margin_mode)
            .field("smp_type", &self.smp_type)
            .field("transport_backend", &self.transport_backend)
            .field("load_ids", &self.load_ids)
            .finish()
    }
}

#[cfg(feature = "python")]
nautilus_core::impl_pyo3_config_getters!(BybitExecutionClientConfig {
    product_types: Vec<BybitProductType>,
    environment: BybitEnvironment,
    base_url_http: Option<String>,
    base_url_ws_private: Option<String>,
    base_url_ws_trade: Option<String>,
    http_timeout_secs: u64,
    max_retries: u32,
    retry_delay_initial_ms: u64,
    retry_delay_max_ms: u64,
    heartbeat_interval_secs: u64,
    auth_timeout_secs: Option<u64>,
    recv_window_ms: u64,
    account_id: Option<AccountId>,
    use_spot_position_reports: bool,
    auto_repay_spot_borrows: bool,
    use_ws_execution_fast: bool,
    margin_mode: Option<BybitMarginMode>,
    transport_backend: TransportBackend,
    load_ids: Option<Vec<InstrumentId>>,
});

impl Default for BybitExecutionClientConfig {
    fn default() -> Self {
        Self::builder().build()
    }
}

impl BybitExecutionClientConfig {
    /// Creates a configuration with default values.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Validates product types, transport settings, reconciliation scope, execution streams, and
    /// endpoint overrides.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - `api_key` or `api_secret` is set to a blank value.
    /// - `product_types` repeats a value.
    /// - `http_timeout_secs`, `retry_delay_initial_ms`, `heartbeat_interval_secs`,
    ///   `auth_timeout_secs`, or `recv_window_ms` is zero.
    /// - `retry_delay_max_ms` is below `retry_delay_initial_ms`.
    /// - Fast execution is enabled in Demo mode.
    /// - Fast execution is enabled with the Option product type.
    /// - `load_ids` contains duplicate or invalid instruments.
    /// - `proxy_url` or an endpoint override in use is blank.
    /// - An official endpoint in use conflicts with the environment, transport, or WebSocket route.
    pub fn validate(&self) -> ConfigResult<()> {
        if self.use_ws_execution_fast && self.environment == BybitEnvironment::Demo {
            return Err(ConfigError::unsupported_value(
                "use_ws_execution_fast",
                "execution.fast is not supported in demo mode",
            ));
        }

        if self.use_ws_execution_fast && self.product_types.contains(&BybitProductType::Option) {
            return Err(ConfigError::unsupported_value(
                "use_ws_execution_fast",
                "execution.fast carries no fee inputs for the Option product type",
            ));
        }

        check_unique_values("product_types", &self.product_types)?;
        self.validate_transport()?;

        if let Some(load_ids) = &self.load_ids {
            check_unique_values("load_ids", load_ids)?;

            for instrument_id in load_ids {
                let product_type = BybitProductType::from_suffix(instrument_id.symbol.as_str());
                let configured = product_type.is_some_and(|product_type| {
                    instrument_id.symbol.as_str().len() > product_type.suffix().len()
                        && if self.product_types.is_empty() {
                            product_type == BybitProductType::Linear
                        } else {
                            self.product_types.contains(&product_type)
                        }
                });

                if instrument_id.venue != *BYBIT_VENUE
                    || instrument_id
                        .symbol
                        .as_str()
                        .bytes()
                        .any(|b| b.is_ascii_lowercase())
                    || !configured
                {
                    return Err(ConfigError::invalid_value(
                        "load_ids",
                        format!(
                            "{instrument_id} is not an uppercase BYBIT instrument in a configured product type"
                        ),
                    ));
                }
            }
        }

        self.validate_endpoints()
    }

    fn validate_transport(&self) -> ConfigResult<()> {
        if let Some(api_key) = &self.api_key {
            check_non_empty_field("api_key", api_key.expose_secret())?;
        }

        if let Some(api_secret) = &self.api_secret {
            check_non_empty_field("api_secret", api_secret.expose_secret())?;
        }

        validate_http_timeout(self.http_timeout_secs)?;
        validate_retry_delays(self.retry_delay_initial_ms, self.retry_delay_max_ms)?;
        validate_heartbeat_interval(self.heartbeat_interval_secs)?;
        validate_proxy_url(self.proxy_url.as_ref())?;
        check_range(
            "auth_timeout_secs",
            self.auth_timeout_secs != Some(0),
            "must be positive",
        )?;
        check_range(
            "recv_window_ms",
            self.recv_window_ms > 0,
            "must be positive",
        )
    }

    fn validate_endpoints(&self) -> ConfigResult<()> {
        validate_endpoint(
            self.base_url_http.as_deref(),
            self.environment,
            Endpoint::Http,
        )?;
        validate_endpoint(
            self.base_url_ws_private.as_deref(),
            self.environment,
            Endpoint::Private,
        )?;

        if self.environment != BybitEnvironment::Demo {
            validate_endpoint(
                self.base_url_ws_trade.as_deref(),
                self.environment,
                Endpoint::Trade,
            )?;
        }

        Ok(())
    }

    /// Returns `true` if both API key and secret are available.
    #[must_use]
    pub fn has_api_credentials(&self) -> bool {
        self.api_key.is_some() && self.api_secret.is_some()
    }

    /// Returns the REST base URL, considering overrides and environment.
    #[must_use]
    pub fn http_base_url(&self) -> String {
        self.base_url_http
            .clone()
            .unwrap_or_else(|| bybit_http_base_url(self.environment).to_string())
    }

    /// Returns the private WebSocket URL, considering overrides and environment.
    #[must_use]
    pub fn ws_private_url(&self) -> String {
        self.base_url_ws_private
            .clone()
            .unwrap_or_else(|| bybit_ws_private_url(self.environment).to_string())
    }

    /// Returns the trade WebSocket URL, considering overrides and environment.
    #[must_use]
    pub fn ws_trade_url(&self) -> String {
        self.base_url_ws_trade
            .clone()
            .unwrap_or_else(|| bybit_ws_trade_url(self.environment).to_string())
    }
}

fn validate_http_timeout(secs: u64) -> ConfigResult<()> {
    check_range("http_timeout_secs", secs > 0, "must be positive")
}

fn validate_retry_delays(initial_ms: u64, max_ms: u64) -> ConfigResult<()> {
    check_range("retry_delay_initial_ms", initial_ms > 0, "must be positive")?;
    check_range(
        "retry_delay_max_ms",
        max_ms >= initial_ms,
        "must be >= retry_delay_initial_ms",
    )
}

fn validate_heartbeat_interval(secs: u64) -> ConfigResult<()> {
    check_range("heartbeat_interval_secs", secs > 0, "must be positive")
}

fn validate_proxy_url(proxy_url: Option<&SecretString>) -> ConfigResult<()> {
    let Some(proxy_url) = proxy_url else {
        return Ok(());
    };

    check_non_empty_field("proxy_url", proxy_url.expose_secret())
}

#[derive(Clone, Copy)]
enum Endpoint<'a> {
    Http,
    Public(&'a [BybitProductType]),
    Private,
    Trade,
}

impl Endpoint<'_> {
    const fn field(self) -> &'static str {
        match self {
            Self::Http => "base_url_http",
            Self::Public(_) => "base_url_ws_public",
            Self::Private => "base_url_ws_private",
            Self::Trade => "base_url_ws_trade",
        }
    }
}

fn validate_endpoint(
    value: Option<&str>,
    environment: BybitEnvironment,
    endpoint: Endpoint<'_>,
) -> ConfigResult<()> {
    let Some(value) = value else {
        return Ok(());
    };

    check_non_empty_field(endpoint.field(), value)?;

    let Ok(url) = Url::parse(value) else {
        return Ok(());
    };

    let result = validate_official_endpoint(&url, environment, endpoint);
    // URL parsing duplicates potentially credential-bearing input
    let _serialization = SecretString::from(String::from(url));
    result
}

fn validate_official_endpoint(
    url: &Url,
    environment: BybitEnvironment,
    endpoint: Endpoint<'_>,
) -> ConfigResult<()> {
    let host = url.host_str().unwrap_or_default().trim_end_matches('.');

    let Some((venue_environment, is_http)) = official_endpoint_environment(host) else {
        return Ok(());
    };

    let field = endpoint.field();

    let expected_environment = match endpoint {
        Endpoint::Public(_) if environment == BybitEnvironment::Demo && host == STREAM_MAINNET => {
            BybitEnvironment::Mainnet
        }
        _ => environment,
    };

    if venue_environment != expected_environment {
        return Err(ConfigError::invalid_value(
            field,
            format!("Bybit {venue_environment:?} endpoint conflicts with {environment:?}"),
        ));
    }

    let schemes = if is_http {
        ["http", "https"]
    } else {
        ["ws", "wss"]
    };

    if is_http != matches!(endpoint, Endpoint::Http) || !schemes.contains(&url.scheme()) {
        return Err(ConfigError::invalid_value(
            field,
            "official Bybit endpoint uses the wrong transport",
        ));
    }

    let path = url.path();
    match endpoint {
        Endpoint::Http if path == "/" && url.query().is_none() && url.fragment().is_none() => {
            Ok(())
        }
        Endpoint::Http => Err(ConfigError::invalid_value(
            field,
            "official Bybit REST base URL must be an origin",
        )),
        Endpoint::Public([product])
            if venue_environment != BybitEnvironment::Demo
                && path.strip_prefix(WS_PUBLIC_PATH) == Some(product.as_str()) =>
        {
            Ok(())
        }
        Endpoint::Public(_) if venue_environment != BybitEnvironment::Demo => {
            Err(ConfigError::invalid_value(
                field,
                "official Bybit public WebSocket endpoint must match the single configured product type",
            ))
        }
        Endpoint::Private if path == "/v5/private" => Ok(()),
        Endpoint::Trade if path == "/v5/trade" => Ok(()),
        _ => Err(ConfigError::invalid_value(
            field,
            "official Bybit endpoint does not serve this route",
        )),
    }
}

fn official_endpoint_environment(host: &str) -> Option<(BybitEnvironment, bool)> {
    match host {
        "api.bybit.com"
        | "api.bytick.com"
        | "api.bybit.tr"
        | "api.bybit.kz"
        | "api.bybitgeorgia.ge"
        | "api.bybit.ae"
        | "api.bybit.eu"
        | "api.bybit.id"
        | "api.manepa.jp"
        | "api.spark-fintech.com" => Some((BybitEnvironment::Mainnet, true)),
        "api-testnet.bybit.com" | "api-testnet.manepa.jp" | "api-testnet.spark-fintech.com" => {
            Some((BybitEnvironment::Testnet, true))
        }
        "api-demo.bybit.com" => Some((BybitEnvironment::Demo, true)),
        STREAM_MAINNET
        | "stream.bybit.tr"
        | "stream.bybit.id"
        | "stream.bybit.kz"
        | "stream.bybitgeorgia.ge"
        | "stream.manepa.jp"
        | "stream.spark-fintech.com" => Some((BybitEnvironment::Mainnet, false)),
        STREAM_TESTNET => Some((BybitEnvironment::Testnet, false)),
        "stream-demo.bybit.com" => Some((BybitEnvironment::Demo, false)),
        _ => None,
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
    use crate::{data::BybitDataClient, execution::BybitExecutionClient};

    #[rstest]
    #[case::spot(BybitEnvironment::Mainnet, &[BybitProductType::Spot], "wss://stream.bybit.com/v5/public/spot", None)]
    #[case::testnet_linear(BybitEnvironment::Testnet, &[BybitProductType::Linear], "wss://stream-testnet.bybit.com/v5/public/linear?keepalive=1", None)]
    #[case::japan(BybitEnvironment::Mainnet, &[BybitProductType::Inverse], "wss://stream.manepa.jp/v5/public/inverse", None)]
    #[case::demo_public(BybitEnvironment::Demo, &[BybitProductType::Option], "wss://stream.bybit.com/v5/public/option", None)]
    #[case::default_linear(BybitEnvironment::Mainnet, &[], "wss://stream.bybit.com/v5/public/linear", None)]
    #[case::default_wrong_product(BybitEnvironment::Mainnet, &[], "wss://stream.bybit.com/v5/public/spot", Some("official Bybit public WebSocket endpoint must match the single configured product type"))]
    #[case::wrong_product(BybitEnvironment::Mainnet, &[BybitProductType::Linear], "wss://stream.bybit.com/v5/public/spot", Some("official Bybit public WebSocket endpoint must match the single configured product type"))]
    #[case::multiple_products(BybitEnvironment::Mainnet, &[BybitProductType::Spot, BybitProductType::Linear], "wss://stream.bybit.com/v5/public/spot", Some("official Bybit public WebSocket endpoint must match the single configured product type"))]
    #[case::wrong_environment(BybitEnvironment::Mainnet, &[BybitProductType::Linear], "wss://STREAM-TESTNET.BYBIT.COM.:443/v5/public/linear", Some("Bybit Testnet endpoint conflicts with Mainnet"))]
    #[case::demo_private_host(BybitEnvironment::Demo, &[BybitProductType::Linear], "wss://stream-demo.bybit.com/v5/public/linear", Some("official Bybit endpoint does not serve this route"))]
    #[case::demo_regional_mainnet(BybitEnvironment::Demo, &[BybitProductType::Linear], "wss://stream.manepa.jp/v5/public/linear", Some("Bybit Mainnet endpoint conflicts with Demo"))]
    #[case::wrong_role(BybitEnvironment::Mainnet, &[BybitProductType::Linear], "wss://stream.bybit.com/v5/private?token=opaque", Some("official Bybit public WebSocket endpoint must match the single configured product type"))]
    #[case::trailing_slash(BybitEnvironment::Testnet, &[BybitProductType::Linear], "wss://stream-testnet.bybit.com/v5/public/linear/", Some("official Bybit public WebSocket endpoint must match the single configured product type"))]
    #[case::opaque_gateway(BybitEnvironment::Testnet, &[BybitProductType::Spot, BybitProductType::Linear], "wss://stream.bybit.com.gateway.example/v5/public/inverse?token=opaque", None)]
    fn test_data_config_public_endpoint_validation(
        #[case] environment: BybitEnvironment,
        #[case] product_types: &[BybitProductType],
        #[case] url: &str,
        #[case] error: Option<&str>,
    ) {
        let config = BybitDataClientConfig {
            product_types: product_types.to_vec(),
            environment,
            base_url_ws_public: Some(url.to_owned()),
            ..Default::default()
        };

        let expected = error.map_or(Ok(()), |reason| {
            Err(ConfigError::invalid_value("base_url_ws_public", reason))
        });

        assert_eq!(config.validate(), expected);

        if error.is_none() {
            for product_type in config.effective_product_types() {
                assert_eq!(config.ws_public_url_for(*product_type), url);
            }
        }
    }

    #[rstest]
    fn test_data_config_multi_product_default_public_routes() {
        let config = BybitDataClientConfig {
            product_types: vec![BybitProductType::Spot, BybitProductType::Linear],
            environment: BybitEnvironment::Testnet,
            ..Default::default()
        };

        assert_eq!(config.validate(), Ok(()));
        assert_eq!(
            config.ws_public_url(),
            "wss://stream-testnet.bybit.com/v5/public/spot"
        );
        assert_eq!(
            config.ws_public_url_for(BybitProductType::Linear),
            "wss://stream-testnet.bybit.com/v5/public/linear",
        );
    }

    #[rstest]
    fn test_data_config_validates_http_and_ignores_private_endpoint() {
        let mut config = BybitDataClientConfig {
            environment: BybitEnvironment::Testnet,
            base_url_http: Some("https://api-testnet.manepa.jp".to_owned()),
            base_url_ws_private: Some("wss://stream.bybit.com/v5/trade".to_owned()),
            ..Default::default()
        };

        assert_eq!(config.validate(), Ok(()));

        config.base_url_http = Some("https://api.manepa.jp".to_owned());
        assert_eq!(
            config.validate(),
            Err(ConfigError::invalid_value(
                "base_url_http",
                "Bybit Mainnet endpoint conflicts with Testnet"
            )),
        );
    }

    #[rstest]
    #[case::mainnet_http(
        BybitEnvironment::Testnet,
        "base_url_http",
        "https://api.bytick.com",
        "Bybit Mainnet endpoint conflicts with Testnet"
    )]
    #[case::japan_testnet_http(
        BybitEnvironment::Mainnet,
        "base_url_http",
        "https://api-testnet.manepa.jp",
        "Bybit Testnet endpoint conflicts with Mainnet"
    )]
    #[case::demo_http(
        BybitEnvironment::Mainnet,
        "base_url_http",
        "https://api-demo.bybit.com",
        "Bybit Demo endpoint conflicts with Mainnet"
    )]
    #[case::testnet_private(
        BybitEnvironment::Mainnet,
        "base_url_ws_private",
        "wss://stream-testnet.bybit.com/v5/private",
        "Bybit Testnet endpoint conflicts with Mainnet"
    )]
    #[case::mainnet_trade(
        BybitEnvironment::Testnet,
        "base_url_ws_trade",
        "wss://stream.manepa.jp/v5/trade",
        "Bybit Mainnet endpoint conflicts with Testnet"
    )]
    #[case::wrong_private_role(
        BybitEnvironment::Mainnet,
        "base_url_ws_private",
        "wss://stream.bybit.com/v5/trade?token=opaque",
        "official Bybit endpoint does not serve this route"
    )]
    #[case::wrong_trade_role(
        BybitEnvironment::Mainnet,
        "base_url_ws_trade",
        "wss://stream.bybit.com/v5/private",
        "official Bybit endpoint does not serve this route"
    )]
    #[case::private_trailing_slash(
        BybitEnvironment::Mainnet,
        "base_url_ws_private",
        "wss://stream.bybit.com/v5/private/",
        "official Bybit endpoint does not serve this route"
    )]
    #[case::wrong_scheme(
        BybitEnvironment::Mainnet,
        "base_url_ws_private",
        "https://stream.bybit.com/v5/private",
        "official Bybit endpoint uses the wrong transport"
    )]
    #[case::wrong_host(
        BybitEnvironment::Mainnet,
        "base_url_ws_trade",
        "wss://api.bybit.com/v5/trade",
        "official Bybit endpoint uses the wrong transport"
    )]
    #[case::wrong_http_transport(
        BybitEnvironment::Mainnet,
        "base_url_http",
        "wss://stream.bybit.com/v5/private",
        "official Bybit endpoint uses the wrong transport"
    )]
    #[case::http_endpoint_path(
        BybitEnvironment::Testnet,
        "base_url_http",
        "https://api-testnet.bybit.com/v5/market/instruments-info",
        "official Bybit REST base URL must be an origin"
    )]
    #[case::http_query(
        BybitEnvironment::Testnet,
        "base_url_http",
        "https://api-testnet.bybit.com?token=opaque",
        "official Bybit REST base URL must be an origin"
    )]
    #[case::http_fragment(
        BybitEnvironment::Testnet,
        "base_url_http",
        "https://api-testnet.bybit.com#opaque",
        "official Bybit REST base URL must be an origin"
    )]
    fn test_execution_config_rejects_conflicting_official_endpoint(
        #[case] environment: BybitEnvironment,
        #[case] field: &str,
        #[case] url: &str,
        #[case] reason: &str,
    ) {
        let mut config = BybitExecutionClientConfig {
            environment,
            ..Default::default()
        };

        let override_url = match field {
            "base_url_http" => &mut config.base_url_http,
            "base_url_ws_private" => &mut config.base_url_ws_private,
            "base_url_ws_trade" => &mut config.base_url_ws_trade,
            _ => unreachable!(),
        };

        *override_url = Some(url.to_owned());

        assert_eq!(
            config.validate(),
            Err(ConfigError::invalid_value(field, reason))
        );
    }

    #[rstest]
    #[case::other_environment("wss://stream-testnet.bybit.com/v5/trade")]
    #[case::blank("")]
    fn test_execution_config_demo_ignores_trade_endpoint(#[case] trade_url: &str) {
        let config = BybitExecutionClientConfig {
            environment: BybitEnvironment::Demo,
            base_url_http: Some("https://api-demo.bybit.com".to_owned()),
            base_url_ws_private: Some(
                "wss://stream-demo.bybit.com/v5/private?max_active_time=1m".to_owned(),
            ),
            base_url_ws_trade: Some(trade_url.to_owned()),
            ..Default::default()
        };

        assert_eq!(config.validate(), Ok(()));
        assert_eq!(config.http_base_url(), "https://api-demo.bybit.com");
        assert_eq!(
            config.ws_private_url(),
            "wss://stream-demo.bybit.com/v5/private?max_active_time=1m"
        );
    }

    #[rstest]
    #[case::zero_http_timeout(|c: &mut BybitDataClientConfig| c.http_timeout_secs = 0, ConfigError::range("http_timeout_secs", "must be positive"))]
    #[case::zero_retry_delay(|c: &mut BybitDataClientConfig| c.retry_delay_initial_ms = 0, ConfigError::range("retry_delay_initial_ms", "must be positive"))]
    #[case::reversed_retry_delays(|c: &mut BybitDataClientConfig| c.retry_delay_max_ms = 999, ConfigError::range("retry_delay_max_ms", "must be >= retry_delay_initial_ms"))]
    #[case::zero_heartbeat(|c: &mut BybitDataClientConfig| c.heartbeat_interval_secs = 0, ConfigError::range("heartbeat_interval_secs", "must be positive"))]
    #[case::blank_proxy(|c: &mut BybitDataClientConfig| c.proxy_url = Some(" ".into()), ConfigError::empty_field("proxy_url"))]
    #[case::empty_http(|c: &mut BybitDataClientConfig| c.base_url_http = Some(String::new()), ConfigError::empty_field("base_url_http"))]
    #[case::blank_ws_public(|c: &mut BybitDataClientConfig| c.base_url_ws_public = Some(" ".to_owned()), ConfigError::empty_field("base_url_ws_public"))]
    fn test_data_config_rejects_invalid_transport_settings(
        #[case] update: fn(&mut BybitDataClientConfig),
        #[case] expected: ConfigError,
    ) {
        let mut config = BybitDataClientConfig::default();
        update(&mut config);

        assert_eq!(config.validate(), Err(expected));
    }

    #[rstest]
    #[case::zero_http_timeout(|c: &mut BybitExecutionClientConfig| c.http_timeout_secs = 0, ConfigError::range("http_timeout_secs", "must be positive"))]
    #[case::zero_retry_delay(|c: &mut BybitExecutionClientConfig| c.retry_delay_initial_ms = 0, ConfigError::range("retry_delay_initial_ms", "must be positive"))]
    #[case::reversed_retry_delays(|c: &mut BybitExecutionClientConfig| c.retry_delay_max_ms = 999, ConfigError::range("retry_delay_max_ms", "must be >= retry_delay_initial_ms"))]
    #[case::zero_heartbeat(|c: &mut BybitExecutionClientConfig| c.heartbeat_interval_secs = 0, ConfigError::range("heartbeat_interval_secs", "must be positive"))]
    #[case::zero_auth_timeout(|c: &mut BybitExecutionClientConfig| c.auth_timeout_secs = Some(0), ConfigError::range("auth_timeout_secs", "must be positive"))]
    #[case::zero_recv_window(|c: &mut BybitExecutionClientConfig| c.recv_window_ms = 0, ConfigError::range("recv_window_ms", "must be positive"))]
    #[case::blank_proxy(|c: &mut BybitExecutionClientConfig| c.proxy_url = Some("".into()), ConfigError::empty_field("proxy_url"))]
    #[case::empty_http(|c: &mut BybitExecutionClientConfig| c.base_url_http = Some(String::new()), ConfigError::empty_field("base_url_http"))]
    #[case::blank_ws_private(|c: &mut BybitExecutionClientConfig| c.base_url_ws_private = Some(" ".to_owned()), ConfigError::empty_field("base_url_ws_private"))]
    #[case::blank_ws_trade(|c: &mut BybitExecutionClientConfig| c.base_url_ws_trade = Some("\t".to_owned()), ConfigError::empty_field("base_url_ws_trade"))]
    #[case::empty_api_key(|c: &mut BybitExecutionClientConfig| c.api_key = Some("".into()), ConfigError::empty_field("api_key"))]
    #[case::blank_api_secret(|c: &mut BybitExecutionClientConfig| c.api_secret = Some(" ".into()), ConfigError::empty_field("api_secret"))]
    fn test_execution_config_rejects_invalid_transport_settings(
        #[case] update: fn(&mut BybitExecutionClientConfig),
        #[case] expected: ConfigError,
    ) {
        let mut config = BybitExecutionClientConfig::default();
        update(&mut config);

        assert_eq!(config.validate(), Err(expected));
    }

    #[rstest]
    fn test_config_accepts_smallest_transport_settings() {
        let data = BybitDataClientConfig {
            http_timeout_secs: 1,
            max_retries: 0,
            retry_delay_initial_ms: 1,
            retry_delay_max_ms: 1,
            heartbeat_interval_secs: 1,
            ..Default::default()
        };

        let execution = BybitExecutionClientConfig {
            http_timeout_secs: 1,
            max_retries: 0,
            retry_delay_initial_ms: 1,
            retry_delay_max_ms: 1,
            heartbeat_interval_secs: 1,
            auth_timeout_secs: Some(1),
            recv_window_ms: 1,
            ..Default::default()
        };

        assert_eq!(data.validate(), Ok(()));
        assert_eq!(execution.validate(), Ok(()));
    }

    #[rstest]
    fn test_data_config_accepts_disabled_and_unused_settings() {
        let config = BybitDataClientConfig {
            api_key: Some("".into()),
            api_secret: Some("".into()),
            base_url_ws_private: Some(String::new()),
            recv_window_ms: 0,
            update_instruments_interval_mins: Some(0),
            instrument_poll_interval_secs: Some(0),
            book_snapshot_timeout_secs: 0,
            ..Default::default()
        };

        assert_eq!(config.validate(), Ok(()));
    }

    #[rstest]
    #[case::none(None, vec![BybitProductType::Linear], true)]
    #[case::empty(Some(vec![]), vec![], true)]
    #[case::linear(Some(vec!["BTCUSDT-LINEAR.BYBIT"]), vec![], true)]
    #[case::spot(Some(vec!["ETHUSDT-SPOT.BYBIT"]), vec![BybitProductType::Spot], true)]
    #[case::foreign_venue(Some(vec!["BTCUSDT-LINEAR.BINANCE"]), vec![], false)]
    #[case::unconfigured(Some(vec!["ETHUSDT-SPOT.BYBIT"]), vec![], false)]
    #[case::no_suffix(Some(vec!["BTCUSDT.BYBIT"]), vec![], false)]
    #[case::empty_linear_symbol(Some(vec!["-LINEAR.BYBIT"]), vec![], false)]
    #[case::empty_spot_symbol(Some(vec!["-SPOT.BYBIT"]), vec![BybitProductType::Spot], false)]
    #[case::empty_inverse_symbol(Some(vec!["-INVERSE.BYBIT"]), vec![BybitProductType::Inverse], false)]
    #[case::empty_option_symbol(Some(vec!["-OPTION.BYBIT"]), vec![BybitProductType::Option], false)]
    #[case::lowercase(Some(vec!["btcusdt-LINEAR.BYBIT"]), vec![], false)]
    #[case::duplicate(Some(vec!["BTCUSDT-LINEAR.BYBIT", "BTCUSDT-LINEAR.BYBIT"]), vec![], false)]
    fn test_execution_reconciliation_scope_validation(
        #[case] ids: Option<Vec<&str>>,
        #[case] product_types: Vec<BybitProductType>,
        #[case] valid: bool,
    ) {
        let load_ids = ids.map(|ids| ids.into_iter().map(InstrumentId::from).collect());

        let config = BybitExecutionClientConfig {
            product_types,
            load_ids,
            ..Default::default()
        };

        let result = config.validate();

        let expected = if valid {
            Ok(())
        } else if config.load_ids.as_ref().unwrap().len() > 1 {
            Err(ConfigError::duplicate("load_ids", None))
        } else {
            let instrument_id = config.load_ids.as_ref().unwrap()[0];
            Err(ConfigError::invalid_value(
                "load_ids",
                format!(
                    "{instrument_id} is not an uppercase BYBIT instrument in a configured product type"
                ),
            ))
        };

        assert_eq!(result, expected);
    }

    #[rstest]
    #[case::duplicate(BybitDataClientConfig {
        product_types: vec![BybitProductType::Linear, BybitProductType::Linear],
        ..Default::default()
    }, ConfigError::duplicate("product_types", None))]
    #[case::endpoint(BybitDataClientConfig {
        base_url_ws_public: Some("wss://stream.bybit.com/v5/public/spot".to_owned()),
        ..Default::default()
    }, ConfigError::invalid_value("base_url_ws_public", "official Bybit public WebSocket endpoint must match the single configured product type"))]
    fn test_data_client_rejects_invalid_config(
        #[case] config: BybitDataClientConfig,
        #[case] expected: ConfigError,
    ) {
        let error = BybitDataClient::new(ClientId::from("BYBIT"), config)
            .expect_err("invalid config must fail before client setup");

        assert_eq!(error.downcast_ref::<ConfigError>(), Some(&expected));
    }

    #[rstest]
    #[case::empty(vec![], false)]
    #[case::distinct(vec![BybitProductType::Spot, BybitProductType::Linear], false)]
    #[case::adjacent(vec![BybitProductType::Linear, BybitProductType::Linear], true)]
    #[case::separated(vec![BybitProductType::Linear, BybitProductType::Spot, BybitProductType::Linear], true)]
    fn test_config_duplicate_types(#[case] values: Vec<BybitProductType>, #[case] duplicate: bool) {
        let data = BybitDataClientConfig {
            product_types: values.clone(),
            ..Default::default()
        };

        let execution = BybitExecutionClientConfig {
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
    #[case::demo_fast(
        BybitEnvironment::Demo,
        vec![BybitProductType::Linear],
        true,
        Some("execution.fast is not supported in demo mode")
    )]
    #[case::demo_standard(BybitEnvironment::Demo, vec![BybitProductType::Linear], false, None)]
    #[case::mainnet_fast(BybitEnvironment::Mainnet, vec![BybitProductType::Linear], true, None)]
    #[case::testnet_fast(BybitEnvironment::Testnet, vec![BybitProductType::Linear], true, None)]
    #[case::option_fast(
        BybitEnvironment::Mainnet,
        vec![BybitProductType::Linear, BybitProductType::Option],
        true,
        Some("execution.fast carries no fee inputs for the Option product type")
    )]
    #[case::option_standard(
        BybitEnvironment::Mainnet,
        vec![BybitProductType::Linear, BybitProductType::Option],
        false,
        None
    )]
    fn test_exec_config_fast_validation(
        #[case] environment: BybitEnvironment,
        #[case] product_types: Vec<BybitProductType>,
        #[case] use_ws_execution_fast: bool,
        #[case] rejection: Option<&str>,
    ) {
        let config = BybitExecutionClientConfig {
            product_types,
            environment,
            use_ws_execution_fast,
            ..Default::default()
        };

        let result = config.validate();

        let expected = rejection.map_or(Ok(()), |reason| {
            Err(ConfigError::unsupported_value(
                "use_ws_execution_fast",
                reason,
            ))
        });

        assert_eq!(result, expected);
    }

    #[rstest]
    fn test_config_debug_redacts_credentials() {
        let data = BybitDataClientConfig {
            api_key: Some("data-api-key".into()),
            api_secret: Some("data-api-secret".into()),
            proxy_url: Some("http://user:data-proxy@localhost".into()),
            ..Default::default()
        };
        let execution = BybitExecutionClientConfig {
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
    fn test_config_debug_shows_public_origin_and_redacts_secret_host() {
        let data = BybitDataClientConfig {
            api_key: Some("AbCdEfGh12345678".into()),
            base_url_http: Some(
                "https://user:http-secret@api.example.com:8443/http-path?token=http-query#http-frag"
                    .to_string(),
            ),
            base_url_ws_public: Some(
                "wss://AbCdEfGh12345678.example.com/ws-path?token=ws-query".to_string(),
            ),
            base_url_ws_private: Some("not a url".to_string()),
            http_timeout_secs: 41,
            ..Default::default()
        };

        let execution = BybitExecutionClientConfig {
            base_url_ws_trade: Some(
                "wss://trade.example.com/trade-path?token=trade-query".to_string(),
            ),
            recv_window_ms: 43,
            ..Default::default()
        };

        let data_debug = format!("{data:?}");
        let execution_debug = format!("{execution:?}");

        assert!(data_debug.contains("base_url_http: Some(\"https://api.example.com:8443\")"));
        assert!(data_debug.contains("base_url_ws_public: Some(\"<redacted>\")"));
        assert!(data_debug.contains("base_url_ws_private: Some(\"<redacted>\")"));
        assert!(data_debug.contains("http_timeout_secs: 41"));
        assert!(execution_debug.contains("base_url_ws_trade: Some(\"wss://trade.example.com\")"));
        assert!(execution_debug.contains("recv_window_ms: 43"));

        for secret in [
            "http-secret",
            "http-path",
            "http-query",
            "http-frag",
            "AbCdEfGh12345678",
            "ws-path",
            "ws-query",
            "trade-path",
            "trade-query",
            "not a url",
        ] {
            assert!(!data_debug.contains(secret), "{secret} in {data_debug}");
            assert!(
                !execution_debug.contains(secret),
                "{secret} in {execution_debug}"
            );
        }
    }

    #[rstest]
    fn config_debug_redacts_a_host_containing_only_the_configured_key() {
        let data = BybitDataClientConfig {
            api_key: Some("secret99".into()),
            base_url_ws_public: Some("wss://gateway-secret99.example.com/public".to_string()),
            ..Default::default()
        };

        let data_debug = format!("{data:?}");

        assert!(data_debug.contains("base_url_ws_public: Some(\"<redacted>\")"));
        assert!(!data_debug.contains("secret99"), "{data_debug}");
    }

    #[rstest]
    #[case("None", BybitOrderSmpType::None)]
    #[case("CancelMaker", BybitOrderSmpType::CancelMaker)]
    #[case("CancelTaker", BybitOrderSmpType::CancelTaker)]
    #[case("CancelBoth", BybitOrderSmpType::CancelBoth)]
    fn test_exec_config_deserializes_smp_type(
        #[case] value: &str,
        #[case] expected: BybitOrderSmpType,
    ) {
        let json = format!(r#"{{"smp_type": "{value}"}}"#);
        let config: BybitExecutionClientConfig = serde_json::from_str(&json).unwrap();

        assert_eq!(config.smp_type, Some(expected));
    }

    #[rstest]
    #[case(r#"{"smp_type": "Other"}"#)]
    #[case(r#"{"smp_type": "cancel-maker"}"#)]
    #[case(r#"{"smp_type": ""}"#)]
    fn test_exec_config_rejects_invalid_smp_type(#[case] json: &str) {
        let err = serde_json::from_str::<BybitExecutionClientConfig>(json).unwrap_err();

        assert!(
            err.to_string().contains("invalid Bybit smp_type"),
            "expected an smp_type rejection, was '{err}'"
        );
    }

    #[rstest]
    fn test_exec_config_smp_type_defaults_to_none() {
        let config: BybitExecutionClientConfig = serde_json::from_str("{}").unwrap();

        assert_eq!(config.smp_type, None);
    }

    #[rstest]
    fn test_data_config_default() {
        let config = BybitDataClientConfig::default();

        assert!(config.bars_timestamp_on_close);
        assert!(!config.has_api_credentials());
        assert_eq!(config.product_types, vec![BybitProductType::Linear]);
        assert_eq!(config.http_timeout_secs, 60);
        assert_eq!(config.heartbeat_interval_secs, 20);
        assert_eq!(config.book_snapshot_timeout_secs, 10);
    }

    #[rstest]
    fn test_data_config_bar_timestamp_builder() {
        assert!(
            BybitDataClientConfig::builder()
                .build()
                .bars_timestamp_on_close
        );
        assert!(
            serde_json::from_str::<BybitDataClientConfig>("{}")
                .unwrap()
                .bars_timestamp_on_close
        );
        let config = BybitDataClientConfig::builder()
            .bars_timestamp_on_close(false)
            .build();
        assert!(!config.bars_timestamp_on_close);
        let config: BybitDataClientConfig =
            serde_json::from_str(r#"{"bars_timestamp_on_close":false}"#).unwrap();
        assert!(!config.bars_timestamp_on_close);
    }

    #[rstest]
    fn test_data_config_with_credentials() {
        let config = BybitDataClientConfig {
            api_key: Some("test_key".into()),
            api_secret: Some("test_secret".into()),
            ..Default::default()
        };

        assert!(config.has_api_credentials());
        assert!(config.requires_private_ws());
    }

    #[rstest]
    fn test_data_config_http_url_mainnet() {
        let config = BybitDataClientConfig {
            environment: BybitEnvironment::Mainnet,
            ..Default::default()
        };

        assert_eq!(config.http_base_url(), "https://api.bybit.com");
    }

    #[rstest]
    fn test_data_config_http_url_testnet() {
        let config = BybitDataClientConfig {
            environment: BybitEnvironment::Testnet,
            ..Default::default()
        };

        assert_eq!(config.http_base_url(), "https://api-testnet.bybit.com");
    }

    #[rstest]
    fn test_data_config_http_url_demo() {
        let config = BybitDataClientConfig {
            environment: BybitEnvironment::Demo,
            ..Default::default()
        };

        assert_eq!(config.http_base_url(), "https://api-demo.bybit.com");
    }

    #[rstest]
    fn test_data_config_custom_urls() {
        let http_url = "https://api.manepa.jp";
        let public_url = "wss://stream.manepa.jp/v5/public/linear";
        let private_url = "wss://stream.manepa.jp/v5/private";

        let config = BybitDataClientConfig {
            product_types: vec![BybitProductType::Linear],
            environment: BybitEnvironment::Mainnet,
            base_url_http: Some(http_url.to_string()),
            base_url_ws_public: Some(public_url.to_string()),
            base_url_ws_private: Some(private_url.to_string()),
            ..Default::default()
        };

        assert_eq!(config.http_base_url(), http_url);
        assert_eq!(config.ws_public_url(), public_url);
        assert_eq!(
            config.ws_public_url_for(BybitProductType::Linear),
            public_url
        );
        assert_eq!(config.ws_public_url_for(BybitProductType::Spot), public_url);
        assert_eq!(config.ws_private_url(), private_url);
    }

    #[rstest]
    fn test_data_config_ws_public_url() {
        let config = BybitDataClientConfig {
            environment: BybitEnvironment::Mainnet,
            ..Default::default()
        };

        assert_eq!(
            config.ws_public_url(),
            "wss://stream.bybit.com/v5/public/linear"
        );
    }

    #[rstest]
    fn test_data_config_ws_public_url_for_spot() {
        let config = BybitDataClientConfig {
            environment: BybitEnvironment::Mainnet,
            ..Default::default()
        };

        assert_eq!(
            config.ws_public_url_for(BybitProductType::Spot),
            "wss://stream.bybit.com/v5/public/spot"
        );
    }

    #[rstest]
    fn test_data_config_ws_private_url() {
        let config = BybitDataClientConfig {
            environment: BybitEnvironment::Mainnet,
            ..Default::default()
        };

        assert_eq!(config.ws_private_url(), "wss://stream.bybit.com/v5/private");
    }

    #[rstest]
    fn test_data_config_ws_private_url_testnet() {
        let config = BybitDataClientConfig {
            environment: BybitEnvironment::Testnet,
            ..Default::default()
        };

        assert_eq!(
            config.ws_private_url(),
            "wss://stream-testnet.bybit.com/v5/private"
        );
    }

    #[rstest]
    fn test_exec_config_default() {
        let config = BybitExecutionClientConfig::default();

        assert!(!config.has_api_credentials());
        assert_eq!(config.product_types, vec![BybitProductType::Linear]);
        assert_eq!(config.http_timeout_secs, 60);
        assert_eq!(config.heartbeat_interval_secs, 20);
    }

    #[rstest]
    fn test_exec_config_with_credentials() {
        let config = BybitExecutionClientConfig {
            api_key: Some("test_key".into()),
            api_secret: Some("test_secret".into()),
            ..Default::default()
        };

        assert!(config.has_api_credentials());
    }

    #[rstest]
    fn test_exec_config_urls() {
        let config = BybitExecutionClientConfig {
            environment: BybitEnvironment::Mainnet,
            ..Default::default()
        };

        assert_eq!(config.http_base_url(), "https://api.bybit.com");
        assert_eq!(config.ws_private_url(), "wss://stream.bybit.com/v5/private");
        assert_eq!(config.ws_trade_url(), "wss://stream.bybit.com/v5/trade");
    }

    #[rstest]
    fn test_exec_config_urls_testnet() {
        let config = BybitExecutionClientConfig {
            environment: BybitEnvironment::Testnet,
            ..Default::default()
        };

        assert_eq!(config.http_base_url(), "https://api-testnet.bybit.com");
        assert_eq!(
            config.ws_private_url(),
            "wss://stream-testnet.bybit.com/v5/private"
        );
        assert_eq!(
            config.ws_trade_url(),
            "wss://stream-testnet.bybit.com/v5/trade"
        );
    }

    #[rstest]
    fn test_exec_config_custom_urls() {
        let http_url = "https://api.manepa.jp";
        let private_url = "wss://stream.manepa.jp/v5/private";
        let trade_url = "wss://stream.manepa.jp/v5/trade";

        let config = BybitExecutionClientConfig {
            product_types: vec![BybitProductType::Linear],
            environment: BybitEnvironment::Mainnet,
            base_url_http: Some(http_url.to_string()),
            base_url_ws_private: Some(private_url.to_string()),
            base_url_ws_trade: Some(trade_url.to_string()),
            ..Default::default()
        };

        assert_eq!(config.validate(), Ok(()));
        assert_eq!(config.http_base_url(), http_url);
        assert_eq!(config.ws_private_url(), private_url);
        assert_eq!(config.ws_trade_url(), trade_url);
    }

    #[rstest]
    #[case::custom_prefix("https://gateway.example/bybit/testnet")]
    #[case::official_origin("https://api.bybit.com/")]
    fn test_exec_config_preserves_rest_base_url(#[case] url: &str) {
        let config = BybitExecutionClientConfig {
            base_url_http: Some(url.to_owned()),
            ..Default::default()
        };

        assert_eq!(config.validate(), Ok(()));
        assert_eq!(config.http_base_url(), url);
    }

    #[rstest]
    fn test_config_japan_testnet_http_url_override() {
        let http_url = "https://api-testnet.manepa.jp";
        let private_url = "wss://stream-testnet.bybit.com/v5/private";

        let data_config = BybitDataClientConfig {
            environment: BybitEnvironment::Testnet,
            base_url_http: Some(http_url.to_string()),
            ..Default::default()
        };

        let execution_config = BybitExecutionClientConfig {
            environment: BybitEnvironment::Testnet,
            base_url_http: Some(http_url.to_string()),
            ..Default::default()
        };

        assert_eq!(data_config.http_base_url(), http_url);
        assert_eq!(
            data_config.ws_public_url_for(BybitProductType::Linear),
            "wss://stream-testnet.bybit.com/v5/public/linear"
        );
        assert_eq!(data_config.ws_private_url(), private_url);
        assert_eq!(execution_config.http_base_url(), http_url);
        assert_eq!(execution_config.ws_private_url(), private_url);
        assert_eq!(
            execution_config.ws_trade_url(),
            "wss://stream-testnet.bybit.com/v5/trade"
        );
    }

    #[rstest]
    fn test_data_config_toml_minimal() {
        let config: BybitDataClientConfig = toml::from_str(
            r#"
environment = "testnet"
product_types = ["spot", "linear"]
http_timeout_secs = 45
"#,
        )
        .unwrap();

        assert_eq!(config.environment, BybitEnvironment::Testnet);
        assert_eq!(
            config.product_types,
            vec![BybitProductType::Spot, BybitProductType::Linear]
        );
        assert_eq!(config.http_timeout_secs, 45);
    }

    #[rstest]
    fn test_exec_config_toml_empty_uses_defaults() {
        let config: BybitExecutionClientConfig = toml::from_str("").unwrap();
        let expected = BybitExecutionClientConfig::default();

        assert_eq!(config.environment, expected.environment);
        assert_eq!(config.product_types, expected.product_types);
        assert_eq!(config.http_timeout_secs, expected.http_timeout_secs);
        assert_eq!(
            config.heartbeat_interval_secs,
            expected.heartbeat_interval_secs,
        );
        assert_eq!(config.recv_window_ms, expected.recv_window_ms);
        assert_eq!(config.transport_backend, expected.transport_backend);
    }

    #[rstest]
    #[case::duplicate(BybitExecutionClientConfig {
        product_types: vec![BybitProductType::Linear, BybitProductType::Linear],
        ..Default::default()
    }, ConfigError::duplicate("product_types", None))]
    #[case::endpoint(BybitExecutionClientConfig {
        base_url_http: Some("https://api-testnet.bybit.com".to_owned()),
        ..Default::default()
    }, ConfigError::invalid_value("base_url_http", "Bybit Testnet endpoint conflicts with Mainnet"))]
    fn test_execution_client_rejects_invalid_config(
        #[case] config: BybitExecutionClientConfig,
        #[case] expected: ConfigError,
    ) {
        let core = ExecutionClientCore::new(
            TraderId::from("TESTER-001"),
            ClientId::from("BYBIT"),
            Venue::from("BYBIT"),
            OmsType::Netting,
            AccountId::from("BYBIT-001"),
            AccountType::Margin,
            None,
            Rc::new(RefCell::new(Cache::default())),
        );

        let error = BybitExecutionClient::new(core, config)
            .expect_err("invalid config must fail before credentials or client setup");

        assert_eq!(error.downcast_ref::<ConfigError>(), Some(&expected));
    }
}
