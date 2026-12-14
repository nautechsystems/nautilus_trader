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

//! Configuration structures for the Derive adapter.

use std::time::Duration;

use nautilus_common::{
    config::{ConfigError, ConfigResult, check_unique_values},
    live::dst::time::Instant,
};
use nautilus_core::string::secret::SecretString;
use nautilus_live::book::DEFAULT_BOOK_SNAPSHOT_TIMEOUT_SECS;
use nautilus_model::identifiers::{AccountId, InstrumentId};
use nautilus_network::{
    backoff::ExponentialBackoff,
    http::Url,
    websocket::{TransportBackend, proxy::ProxyTarget},
};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use crate::{
    common::{
        consts::{
            CANCEL_ON_DISCONNECT_CONFIRMATION_TIMEOUT_SECS, DERIVE_VENUE, HTTP_MAX_RETRIES,
            HTTP_RETRY_DELAY_INITIAL_MS, HTTP_RETRY_DELAY_MAX_MS, HTTP_TIMEOUT, MAX_SIGNATURE_TTL,
            MIN_SIGNATURE_TTL, RECONNECT_TIMEOUT,
        },
        enums::DeriveEnvironment,
        retry::http_retry_config,
        urls,
    },
    providers::normalize_currency,
    signing::encoding::decimal_to_scaled_u256,
};

/// Configuration for the Derive data client.
#[derive(Clone, Debug, Serialize, Deserialize, bon::Builder)]
#[builder(on(SecretString, into))]
#[serde(default, deny_unknown_fields)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.adapters.derive", from_py_object)
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.adapters.derive")
)]
pub struct DeriveDataClientConfig {
    /// The Derive environment to connect to.
    #[builder(default)]
    pub environment: DeriveEnvironment,
    /// Override for the REST API base URL.
    pub base_url_rest: Option<SecretString>,
    /// Override for the WebSocket URL.
    pub base_url_ws: Option<SecretString>,
    /// Optional proxy URL for HTTP and WebSocket transports.
    pub proxy_url: Option<SecretString>,
    /// HTTP timeout in seconds.
    #[builder(default = HTTP_TIMEOUT.as_secs())]
    pub http_timeout_secs: u64,
    /// Optional per-operation WebSocket timeout in seconds (login, subscribe,
    /// reads, writes). When unset, the low-level `WS_REQUEST_TIMEOUT` applies.
    pub ws_timeout_secs: Option<u64>,
    /// Maximum wait for an initial, post-reconnect, or recovery book snapshot, in seconds.
    /// A zero value disables snapshot deadlines.
    #[builder(default = DEFAULT_BOOK_SNAPSHOT_TIMEOUT_SECS)]
    pub book_snapshot_timeout_secs: u64,
    /// Maximum receive age of advancing book snapshots before recovery, in seconds.
    /// Empty snapshots count as updates; a zero value disables stale book recovery.
    #[builder(default = 120)]
    pub book_stale_threshold_secs: u64,
    /// Interval in minutes for refreshing instruments of configured currencies.
    /// A zero value disables periodic refresh.
    #[builder(default = 60)]
    pub update_instruments_interval_mins: u64,
    /// Underlying currencies to load on connect. Empty means lazy-load by
    /// instrument ID when subscribing.
    #[builder(default)]
    pub currencies: Vec<String>,
    /// Whether instrument loading includes expired instruments.
    #[builder(default)]
    pub include_expired: bool,
    /// Whether subscriptions may fetch missing instruments before sending the
    /// WebSocket request.
    #[builder(default = true)]
    pub auto_load_missing_instruments: bool,
    /// WebSocket transport backend (defaults to `Sockudo`).
    #[builder(default)]
    pub transport_backend: TransportBackend,
    /// Maximum retries for idempotent REST reads.
    #[builder(default = HTTP_MAX_RETRIES)]
    pub max_retries: u32,
    /// Initial REST retry delay in milliseconds.
    #[builder(default = HTTP_RETRY_DELAY_INITIAL_MS)]
    pub retry_delay_initial_ms: u64,
    /// Maximum REST retry backoff in milliseconds, before applying any server retry hint.
    #[builder(default = HTTP_RETRY_DELAY_MAX_MS)]
    pub retry_delay_max_ms: u64,
    /// Deadline in seconds for each initial or reconnect WebSocket transport attempt.
    #[builder(default = RECONNECT_TIMEOUT.as_secs())]
    pub ws_connect_timeout_secs: u64,
}

#[cfg(feature = "python")]
nautilus_core::impl_pyo3_config_getters!(DeriveDataClientConfig {
    environment: DeriveEnvironment,
    http_timeout_secs: u64,
    ws_timeout_secs: Option<u64>,
    book_snapshot_timeout_secs: u64,
    book_stale_threshold_secs: u64,
    update_instruments_interval_mins: u64,
    currencies: Vec<String>,
    include_expired: bool,
    auto_load_missing_instruments: bool,
    transport_backend: TransportBackend,
    max_retries: u32,
    retry_delay_initial_ms: u64,
    retry_delay_max_ms: u64,
    ws_connect_timeout_secs: u64,
});

impl Default for DeriveDataClientConfig {
    fn default() -> Self {
        Self::builder().build()
    }
}

impl DeriveDataClientConfig {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Validates data client settings.
    ///
    /// # Errors
    ///
    /// Returns an error if currency entries are blank or duplicated, or if URLs, timeouts,
    /// or retry delays are invalid.
    pub fn validate(&self) -> ConfigResult<()> {
        validate_endpoints(&self.base_url_rest, &self.base_url_ws, None)?;
        validate_proxy(&self.proxy_url)?;
        validate_timeouts(
            self.http_timeout_secs,
            self.ws_timeout_secs,
            self.ws_connect_timeout_secs,
        )?;
        validate_retry_delays(self.retry_delay_initial_ms, self.retry_delay_max_ms)?;

        let mut normalized = Vec::with_capacity(self.currencies.len());

        for currency in &self.currencies {
            let currency = normalize_currency(currency).ok_or_else(|| {
                ConfigError::invalid_value("currencies", "entries must not be blank")
            })?;

            normalized.push(currency);
        }

        check_unique_values("currencies", &normalized)
    }

    /// Returns the REST API base URL, respecting environment and overrides.
    #[must_use]
    pub fn rest_url(&self) -> String {
        self.base_url_rest.as_ref().map_or_else(
            || urls::rest_url(self.environment).to_string(),
            |url| url.expose_secret().to_string(),
        )
    }

    /// Returns the WebSocket URL, respecting environment and overrides.
    #[must_use]
    pub fn ws_url(&self) -> String {
        self.base_url_ws.as_ref().map_or_else(
            || urls::ws_url(self.environment).to_string(),
            |url| url.expose_secret().to_string(),
        )
    }
}

/// Configuration for the Derive execution client.
#[derive(Clone, Debug, Serialize, Deserialize, bon::Builder)]
#[builder(on(SecretString, into))]
#[serde(default, deny_unknown_fields)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.adapters.derive", from_py_object)
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.adapters.derive")
)]
pub struct DeriveExecutionClientConfig {
    /// Account identifier for the execution client.
    #[builder(default = AccountId::from("DERIVE-001"))]
    pub account_id: AccountId,
    /// Owner's EOA or multisig address (`X-DeriveWallet`). Falls back
    /// to `DERIVE_WALLET_ADDRESS` (or `DERIVE_TESTNET_WALLET_ADDRESS` on
    /// testnet) when unset.
    pub wallet_address: Option<String>,
    /// secp256k1 session-key private key in hex (with or without `0x` prefix).
    /// Falls back to `DERIVE_SESSION_PRIVATE_KEY` (or
    /// `DERIVE_TESTNET_SESSION_PRIVATE_KEY` on testnet) when unset.
    pub session_key: Option<SecretString>,
    /// Subaccount identifier. Falls back to `DERIVE_SUBACCOUNT_ID` (or
    /// `DERIVE_TESTNET_SUBACCOUNT_ID` on testnet) when unset.
    pub subaccount_id: Option<u64>,
    /// The Derive environment to connect to.
    #[builder(default)]
    pub environment: DeriveEnvironment,
    /// Override for the REST API base URL.
    pub base_url_rest: Option<SecretString>,
    /// Override for the WebSocket URL.
    pub base_url_ws: Option<SecretString>,
    /// Optional proxy URL for HTTP and WebSocket transports.
    pub proxy_url: Option<SecretString>,
    /// HTTP timeout in seconds.
    #[builder(default = HTTP_TIMEOUT.as_secs())]
    pub http_timeout_secs: u64,
    /// Maximum number of retry attempts for HTTP requests.
    #[builder(default = HTTP_MAX_RETRIES)]
    pub max_retries: u32,
    /// Initial retry delay in milliseconds.
    #[builder(default = HTTP_RETRY_DELAY_INITIAL_MS)]
    pub retry_delay_initial_ms: u64,
    /// Maximum retry delay in milliseconds.
    #[builder(default = HTTP_RETRY_DELAY_MAX_MS)]
    pub retry_delay_max_ms: u64,
    /// Optional per-operation WebSocket timeout in seconds (login, subscribe,
    /// reads, writes). When unset, the low-level `WS_REQUEST_TIMEOUT` applies.
    pub ws_timeout_secs: Option<u64>,
    /// Positive per-contract USDC fee cap required for execution and signed into every order.
    /// Allow for the venue's flat taker fee divided by fill size on orders that can cross.
    pub max_fee_per_contract: Option<Decimal>,
    /// WebSocket transport backend (defaults to `Sockudo`).
    #[builder(default)]
    pub transport_backend: TransportBackend,
    /// Override for the EIP-712 domain separator. Falls back to the shipped
    /// v3 constant for the configured environment when unset.
    pub domain_separator: Option<String>,
    /// Override for the EIP-712 action typehash. Falls back to the shipped
    /// [`crate::common::consts::ACTION_TYPEHASH`] when unset.
    pub action_typehash: Option<String>,
    /// Override for the Trade module contract address. Falls back to the
    /// shipped per-environment constant when unset.
    pub trade_module_address: Option<String>,
    /// Signature expiry TTL in seconds for normal orders and replaces (added
    /// to the wall clock before signing). Must be greater than the venue
    /// minimum ([`crate::common::consts::MIN_SIGNATURE_TTL`], 10s) and at most 120 days.
    #[builder(default = 600)]
    pub signature_expiry_secs: u64,
    /// Slippage bound applied to market orders when deriving a worst-acceptable
    /// limit price from the cached top-of-book quote. Expressed in basis points
    /// (1 bp = 0.01%). Defaults to 50 bp = 0.5%.
    #[builder(default = 50)]
    pub market_order_slippage_bps: u32,
    /// Maximum wallet matching requests per second across HTTP, WebSocket,
    /// session keys, and subaccounts on the same API host. Defaults to 1 when
    /// unset. The first explicit setting for a wallet is shared by all clients;
    /// the limiter ignores conflicting later settings. Verify deployed budgets with
    /// `public/getRateLimits`. See <https://docs.derive.xyz/rate-limits>.
    pub max_matching_requests_per_second: Option<u32>,
    /// Per-wallet/instrument token refill rate for perpetuals, spot, and options.
    /// Defaults to 1 token per second; capacity is five times the configured rate.
    /// Clients for the same wallet on the same API host share the first explicit
    /// setting, independently of the wallet matching allowance. Instrument budgets
    /// are absent from `public/getRateLimits`.
    /// See <https://docs.derive.xyz/rate-limits>.
    pub max_per_instrument_matching_requests_per_second: Option<u32>,
    /// Enables wallet-wide cancel-on-disconnect before accepting orders and tags resting limit orders
    /// with `mmp: true`. Requires `Trade(All)` across all subaccounts and signature expiry at most
    /// 15 minutes. False leaves the wallet setting unchanged. Shutdown never disables the setting.
    #[builder(default)]
    pub cancel_on_disconnect: bool,
    /// Instruments included in reconciliation. `None` or empty includes every Derive instrument.
    pub load_ids: Option<Vec<InstrumentId>>,
    /// Deadline in seconds for each initial or reconnect WebSocket transport attempt.
    #[builder(default = RECONNECT_TIMEOUT.as_secs())]
    pub ws_connect_timeout_secs: u64,
    /// Deadline in seconds for confirming the wallet setting through REST after enabling it.
    #[builder(default = CANCEL_ON_DISCONNECT_CONFIRMATION_TIMEOUT_SECS)]
    pub cancel_on_disconnect_confirmation_timeout_secs: u64,
}

#[cfg(feature = "python")]
nautilus_core::impl_pyo3_config_getters!(DeriveExecutionClientConfig {
    account_id: AccountId,
    wallet_address: Option<String>,
    subaccount_id: Option<u64>,
    environment: DeriveEnvironment,
    http_timeout_secs: u64,
    max_retries: u32,
    retry_delay_initial_ms: u64,
    retry_delay_max_ms: u64,
    ws_timeout_secs: Option<u64>,
    max_fee_per_contract: Option<Decimal>,
    transport_backend: TransportBackend,
    domain_separator: Option<String>,
    action_typehash: Option<String>,
    trade_module_address: Option<String>,
    signature_expiry_secs: u64,
    market_order_slippage_bps: u32,
    max_matching_requests_per_second: Option<u32>,
    max_per_instrument_matching_requests_per_second: Option<u32>,
    cancel_on_disconnect: bool,
    load_ids: Option<Vec<InstrumentId>>,
    ws_connect_timeout_secs: u64,
    cancel_on_disconnect_confirmation_timeout_secs: u64,
});

impl Default for DeriveExecutionClientConfig {
    fn default() -> Self {
        Self::builder().build()
    }
}

impl DeriveExecutionClientConfig {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns true when wallet, session-key, and subaccount are all populated
    /// **in this config**. Environment-variable fallbacks documented on the
    /// individual fields are resolved at factory-construction time, not here;
    /// callers that need a "credentials available anywhere" check should
    /// inspect both this method and the relevant env vars.
    #[must_use]
    pub fn has_credentials(&self) -> bool {
        self.wallet_address
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
            && self
                .session_key
                .as_ref()
                .map(SecretString::expose_secret)
                .is_some_and(|s| !s.trim().is_empty())
            && self.subaccount_id.is_some()
    }

    /// Validates execution configuration invariants.
    ///
    /// # Errors
    ///
    /// Returns an error if connectivity, retry, instrument scope, or order settings are invalid.
    pub fn validate(&self) -> anyhow::Result<()> {
        self.validate_load_ids()?;
        validate_endpoints(
            &self.base_url_rest,
            &self.base_url_ws,
            Some(self.environment),
        )?;
        validate_proxy(&self.proxy_url)?;
        validate_timeouts(
            self.http_timeout_secs,
            self.ws_timeout_secs,
            self.ws_connect_timeout_secs,
        )?;
        validate_retry_delays(self.retry_delay_initial_ms, self.retry_delay_max_ms)?;
        validate_timeout(
            "cancel_on_disconnect_confirmation_timeout_secs",
            self.cancel_on_disconnect_confirmation_timeout_secs,
        )?;

        let Some(max_fee_per_contract) = self.max_fee_per_contract else {
            anyhow::bail!("max_fee_per_contract is required");
        };

        if max_fee_per_contract <= Decimal::ZERO {
            anyhow::bail!("max_fee_per_contract must be greater than zero");
        }

        decimal_to_scaled_u256(max_fee_per_contract)
            .map_err(|reason| ConfigError::invalid_value("max_fee_per_contract", reason))?;

        validate_signature_expiry(self.signature_expiry_secs)?;

        if self.cancel_on_disconnect && self.signature_expiry_secs > 15 * 60 {
            anyhow::bail!(
                "cancel_on_disconnect requires signature_expiry_secs at most 900 seconds"
            );
        }

        if self.market_order_slippage_bps >= 10_000 {
            anyhow::bail!("market_order_slippage_bps must be less than 10000");
        }

        for (field, value) in [
            (
                "max_matching_requests_per_second",
                self.max_matching_requests_per_second,
            ),
            (
                "max_per_instrument_matching_requests_per_second",
                self.max_per_instrument_matching_requests_per_second,
            ),
        ] {
            if value == Some(0) {
                return Err(ConfigError::invalid_value(field, "must be greater than zero").into());
            }
        }

        Ok(())
    }

    pub(crate) fn validate_load_ids(&self) -> ConfigResult<()> {
        if let Some(ids) = &self.load_ids {
            check_unique_values("load_ids", ids)?;
            for id in ids {
                if id.venue != *DERIVE_VENUE {
                    return Err(ConfigError::invalid_value(
                        "load_ids",
                        format!("{id} is not a DERIVE instrument"),
                    ));
                }
            }
        }

        Ok(())
    }

    /// Returns the REST API base URL, respecting environment and overrides.
    #[must_use]
    pub fn rest_url(&self) -> String {
        self.base_url_rest.as_ref().map_or_else(
            || urls::rest_url(self.environment).to_string(),
            |url| url.expose_secret().to_string(),
        )
    }

    /// Returns the WebSocket URL, respecting environment and overrides.
    #[must_use]
    pub fn ws_url(&self) -> String {
        self.base_url_ws.as_ref().map_or_else(
            || urls::ws_url(self.environment).to_string(),
            |url| url.expose_secret().to_string(),
        )
    }
}

fn validate_endpoints(
    rest: &Option<SecretString>,
    ws: &Option<SecretString>,
    execution_environment: Option<DeriveEnvironment>,
) -> ConfigResult<()> {
    for (field, value, schemes, default_url) in [
        (
            "base_url_rest",
            rest,
            ["http", "https"],
            urls::rest_url as fn(DeriveEnvironment) -> &'static str,
        ),
        ("base_url_ws", ws, ["ws", "wss"], urls::ws_url),
    ] {
        let Some(value) = value else { continue };

        let raw = value.expose_secret();

        let endpoint = Url::parse(raw)
            .ok()
            .filter(|url| url.has_host() && schemes.contains(&url.scheme()))
            .filter(|_| {
                !raw.bytes()
                    .any(|byte| byte.is_ascii_control() || byte == b' ')
            })
            .ok_or_else(|| {
                ConfigError::invalid_value(
                    field,
                    format!(
                        "expected a {}:// or {}:// URL with a host",
                        schemes[0], schemes[1]
                    ),
                )
            })?;

        let Some(environment) = execution_environment else {
            continue;
        };

        let opposite = match environment {
            DeriveEnvironment::Mainnet => DeriveEnvironment::Testnet,
            DeriveEnvironment::Testnet => DeriveEnvironment::Mainnet,
        };

        let opposite_url = Url::parse(default_url(opposite)).expect("valid Derive URL");
        if endpoint.host_str().map(|host| host.trim_end_matches('.')) == opposite_url.host_str() {
            return Err(ConfigError::invalid_value(
                field,
                format!("points to Derive {opposite:?}, expected {environment:?}"),
            ));
        }
    }

    Ok(())
}

fn validate_proxy(proxy: &Option<SecretString>) -> ConfigResult<()> {
    if let Some(value) = proxy {
        ProxyTarget::parse(value.expose_secret()).map_err(|_| {
            ConfigError::invalid_value(
                "proxy_url",
                "expected an http:// or https:// proxy URL with a host",
            )
        })?;
    }

    Ok(())
}

fn validate_timeouts(
    http_secs: u64,
    ws_secs: Option<u64>,
    ws_connect_secs: u64,
) -> ConfigResult<()> {
    validate_timeout("http_timeout_secs", http_secs)?;

    if let Some(secs) = ws_secs {
        validate_timeout("ws_timeout_secs", secs)?;
    }

    validate_timeout("ws_connect_timeout_secs", ws_connect_secs)?;
    if ws_connect_secs.checked_mul(1_000).is_none() {
        return Err(ConfigError::invalid_value(
            "ws_connect_timeout_secs",
            "exceeds the millisecond range",
        ));
    }

    Ok(())
}

fn validate_timeout(field: &str, secs: u64) -> ConfigResult<()> {
    if secs == 0 {
        return Err(ConfigError::invalid_value(
            field,
            "must be greater than zero",
        ));
    }

    if Instant::now()
        .checked_add(Duration::from_secs(secs))
        .is_none()
    {
        return Err(ConfigError::invalid_value(
            field,
            "exceeds the supported clock range",
        ));
    }

    Ok(())
}

fn validate_retry_delays(initial_ms: u64, max_ms: u64) -> ConfigResult<()> {
    let policy = http_retry_config(0, initial_ms, max_ms);
    ExponentialBackoff::new(
        Duration::from_millis(policy.initial_delay_ms),
        Duration::from_millis(policy.max_delay_ms),
        policy.backoff_factor,
        policy.jitter_ms,
        policy.immediate_first,
    )
    .map_err(|e| {
        ConfigError::invalid_value("retry_delay_initial_ms / retry_delay_max_ms", e.to_string())
    })?;

    Ok(())
}

pub(crate) fn validate_signature_expiry(secs: u64) -> anyhow::Result<()> {
    let min_ttl_secs = MIN_SIGNATURE_TTL.as_secs();
    if secs <= min_ttl_secs {
        anyhow::bail!(
            "signature_expiry_secs {secs}s must be greater than the Derive minimum {min_ttl_secs}s"
        );
    }

    if secs > MAX_SIGNATURE_TTL.as_secs() {
        anyhow::bail!("signature_expiry_secs exceeds the Derive maximum of 120 days");
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use nautilus_common::config::ConfigError;
    use nautilus_core::string::secret::REDACTED;
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case::blank_rest(|config: &mut DeriveDataClientConfig| config.base_url_rest = Some(" ".into()), "invalid base_url_rest:")]
    #[case::whitespace_rest(|config: &mut DeriveDataClientConfig| config.base_url_rest = Some("https://example.test ".into()), "invalid base_url_rest:")]
    #[case::malformed_ws(|config: &mut DeriveDataClientConfig| config.base_url_ws = Some("https://example.test/v3".into()), "invalid base_url_ws:")]
    #[case::whitespace_ws(|config: &mut DeriveDataClientConfig| config.base_url_ws = Some("wss://example.test/v3/ws ".into()), "invalid base_url_ws:")]
    #[case::socks_proxy(|config: &mut DeriveDataClientConfig| config.proxy_url = Some("socks5://example.test:1080".into()), "invalid proxy_url:")]
    #[case::zero_http(|config: &mut DeriveDataClientConfig| config.http_timeout_secs = 0, "invalid http_timeout_secs:")]
    #[case::overflow_http(|config: &mut DeriveDataClientConfig| config.http_timeout_secs = u64::MAX, "invalid http_timeout_secs: exceeds the supported clock range")]
    #[case::zero_ws(|config: &mut DeriveDataClientConfig| config.ws_timeout_secs = Some(0), "invalid ws_timeout_secs:")]
    #[case::zero_ws_connect(|config: &mut DeriveDataClientConfig| config.ws_connect_timeout_secs = 0, "invalid ws_connect_timeout_secs:")]
    #[case::overflow_ws_connect(|config: &mut DeriveDataClientConfig| config.ws_connect_timeout_secs = u64::MAX, "invalid ws_connect_timeout_secs:")]
    #[case::zero_retry_delay(|config: &mut DeriveDataClientConfig| { config.max_retries = 0; config.retry_delay_initial_ms = 0; }, "invalid retry_delay_initial_ms / retry_delay_max_ms:")]
    #[case::reversed_retry_delays(|config: &mut DeriveDataClientConfig| config.retry_delay_max_ms = 1, "invalid retry_delay_initial_ms / retry_delay_max_ms:")]
    fn test_data_config_rejects_invalid_connectivity(
        #[case] configure: fn(&mut DeriveDataClientConfig),
        #[case] expected: &str,
    ) {
        let mut config = DeriveDataClientConfig::default();
        configure(&mut config);

        let error = config.validate().unwrap_err();

        assert!(error.to_string().starts_with(expected), "{error}");
    }

    #[rstest]
    #[case::rest(
        DeriveEnvironment::Mainnet,
        Some("https://testnet.api.derive.xyz/v3"),
        None,
        "invalid base_url_rest: points to Derive Testnet, expected Mainnet"
    )]
    #[case::websocket(
        DeriveEnvironment::Testnet,
        None,
        Some("wss://API.DERIVE.XYZ.:8443/v3/ws"),
        "invalid base_url_ws: points to Derive Mainnet, expected Testnet"
    )]
    fn test_execution_rejects_opposite_network_endpoint(
        #[case] environment: DeriveEnvironment,
        #[case] rest: Option<&str>,
        #[case] ws: Option<&str>,
        #[case] expected: &str,
    ) {
        let config = DeriveExecutionClientConfig {
            environment,
            base_url_rest: rest.map(Into::into),
            base_url_ws: ws.map(Into::into),
            max_fee_per_contract: Some(Decimal::ONE),
            ..Default::default()
        };

        assert_eq!(config.validate().unwrap_err().to_string(), expected);
    }

    #[rstest]
    #[case::unset(None)]
    #[case::empty(Some(vec![]))]
    #[case::explicit(Some(vec![InstrumentId::from("ETH-PERP.DERIVE"), InstrumentId::from("BTC-PERP.DERIVE")]))]
    fn test_load_ids_configuration_roundtrip(#[case] load_ids: Option<Vec<InstrumentId>>) {
        let config = DeriveExecutionClientConfig {
            max_fee_per_contract: Some(Decimal::ONE),
            load_ids: load_ids.clone(),
            ..Default::default()
        };

        config.validate().unwrap();
        let encoded = serde_json::to_string(&config).unwrap();
        let decoded: DeriveExecutionClientConfig = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded.load_ids, load_ids);
    }

    #[rstest]
    #[case::duplicate(vec![InstrumentId::from("ETH-PERP.DERIVE"), InstrumentId::from("ETH-PERP.DERIVE")], "duplicate load_ids")]
    #[case::other_venue(vec![InstrumentId::from("ETH-PERP.BINANCE")], "invalid load_ids: ETH-PERP.BINANCE is not a DERIVE instrument")]
    fn test_load_ids_reject_invalid_selection(
        #[case] load_ids: Vec<InstrumentId>,
        #[case] expected: &str,
    ) {
        let config = DeriveExecutionClientConfig {
            max_fee_per_contract: Some(Decimal::ONE),
            load_ids: Some(load_ids),
            ..Default::default()
        };

        assert_eq!(config.validate().unwrap_err().to_string(), expected);
    }

    #[rstest]
    fn test_config_builders_accept_plain_strings() {
        let data = DeriveDataClientConfig::builder()
            .base_url_rest("https://literal-rest.example/data")
            .base_url_ws("wss://literal-ws.example/data")
            .proxy_url("http://literal-proxy.example")
            .build();

        let execution = DeriveExecutionClientConfig::builder()
            .base_url_rest("https://owned-rest.example/execution".to_string())
            .base_url_ws("wss://owned-ws.example/execution".to_string())
            .proxy_url("http://owned-proxy.example".to_string())
            .session_key("SESSION_KEY_SENTINEL".to_string())
            .build();

        assert_eq!(data.rest_url(), "https://literal-rest.example/data");
        assert_eq!(data.ws_url(), "wss://literal-ws.example/data");
        assert_eq!(
            data.proxy_url.as_ref().map(SecretString::expose_secret),
            Some("http://literal-proxy.example")
        );
        assert_eq!(execution.rest_url(), "https://owned-rest.example/execution");
        assert_eq!(execution.ws_url(), "wss://owned-ws.example/execution");
        assert_eq!(
            execution
                .proxy_url
                .as_ref()
                .map(SecretString::expose_secret),
            Some("http://owned-proxy.example")
        );
        assert_eq!(
            execution
                .session_key
                .as_ref()
                .map(SecretString::expose_secret),
            Some("SESSION_KEY_SENTINEL")
        );
    }

    #[rstest]
    #[case::credentials(
        "https://REST_USER:REST_PASSWORD@rest.example:8443/REST_PATH?token=REST_QUERY#REST_FRAGMENT",
        "wss://WS_USER:WS_PASSWORD@stream.example:9443/WS_PATH?token=WS_QUERY#WS_FRAGMENT"
    )]
    #[case::invalid("REST_PATH", "WS_PATH")]
    #[case::unsupported("file:///REST_PATH", "file:///WS_PATH")]
    fn test_config_debug_redacts_endpoint_overrides(#[case] rest: &str, #[case] ws: &str) {
        let proxy = "http://PROXY_USER:PROXY_PASSWORD@proxy.example:8080";
        let session_key = "SESSION_KEY_SENTINEL";

        let data = DeriveDataClientConfig {
            base_url_rest: Some(rest.into()),
            base_url_ws: Some(ws.into()),
            proxy_url: Some(proxy.into()),
            ..Default::default()
        };

        let execution = DeriveExecutionClientConfig {
            base_url_rest: Some(rest.into()),
            base_url_ws: Some(ws.into()),
            proxy_url: Some(proxy.into()),
            session_key: Some(session_key.into()),
            ..Default::default()
        };

        let data_roundtrip: DeriveDataClientConfig =
            serde_json::from_value(serde_json::to_value(&data).unwrap()).unwrap();
        let execution_roundtrip: DeriveExecutionClientConfig =
            serde_json::from_value(serde_json::to_value(&execution).unwrap()).unwrap();

        assert_eq!(data.rest_url(), rest);
        assert_eq!(data.ws_url(), ws);
        assert_eq!(execution.rest_url(), rest);
        assert_eq!(execution.ws_url(), ws);
        assert_eq!(
            data_roundtrip
                .base_url_rest
                .as_ref()
                .map(SecretString::expose_secret),
            Some(rest)
        );
        assert_eq!(
            data_roundtrip
                .base_url_ws
                .as_ref()
                .map(SecretString::expose_secret),
            Some(ws)
        );
        assert_eq!(
            execution_roundtrip
                .base_url_rest
                .as_ref()
                .map(SecretString::expose_secret),
            Some(rest)
        );
        assert_eq!(
            execution_roundtrip
                .base_url_ws
                .as_ref()
                .map(SecretString::expose_secret),
            Some(ws)
        );

        for debug in [format!("{data:?}"), format!("{execution:?}")] {
            assert!(debug.contains(&format!("base_url_rest: Some({REDACTED})")));
            assert!(debug.contains(&format!("base_url_ws: Some({REDACTED})")));
            assert!(debug.contains(&format!("proxy_url: Some({REDACTED})")));
        }

        for debug in [
            format!("{data:?}"),
            format!("{data:#?}"),
            format!("{execution:?}"),
            format!("{execution:#?}"),
        ] {
            for marker in [
                "rest.example",
                "stream.example",
                "REST_USER",
                "REST_PASSWORD",
                "REST_PATH",
                "REST_QUERY",
                "REST_FRAGMENT",
                "WS_USER",
                "WS_PASSWORD",
                "WS_PATH",
                "WS_QUERY",
                "WS_FRAGMENT",
                "PROXY_USER",
                "PROXY_PASSWORD",
                "proxy.example",
                session_key,
            ] {
                assert!(!debug.contains(marker), "Debug disclosed {marker}");
            }
        }
    }

    #[rstest]
    #[case("currencies")]
    fn test_data_config_rejects_duplicate_selections(#[case] field: &str) {
        let mut input = serde_json::to_value(DeriveDataClientConfig::default()).unwrap();
        input[field] = serde_json::json!(["first", "second", "first"]);
        let config: DeriveDataClientConfig = serde_json::from_value(input).unwrap();
        let original = serde_json::to_value(&config).unwrap();
        let result = config.validate();

        assert_eq!(result, Err(ConfigError::duplicate(field, None)));
        assert_eq!(serde_json::to_value(&config).unwrap(), original);
    }

    #[rstest]
    fn test_data_config_defaults() {
        let config = DeriveDataClientConfig::default();
        assert_eq!(config.environment, DeriveEnvironment::Mainnet);
        assert_eq!(config.http_timeout_secs, 10);
        assert_eq!(config.ws_timeout_secs, None);
        assert_eq!(config.update_instruments_interval_mins, 60);
        assert!(config.currencies.is_empty());
        assert!(!config.include_expired);
        assert!(config.auto_load_missing_instruments);
    }

    #[rstest]
    fn test_data_config_urls_mainnet() {
        let config = DeriveDataClientConfig::default();
        assert_eq!(config.rest_url(), "https://api.derive.xyz/v3");
        assert_eq!(config.ws_url(), "wss://api.derive.xyz/v3/ws");
    }

    #[rstest]
    fn test_data_config_urls_testnet() {
        let config = DeriveDataClientConfig {
            environment: DeriveEnvironment::Testnet,
            ..DeriveDataClientConfig::default()
        };

        assert_eq!(config.rest_url(), "https://testnet.api.derive.xyz/v3");
        assert_eq!(config.ws_url(), "wss://testnet.api.derive.xyz/v3/ws");
    }

    #[rstest]
    #[case(
        DeriveEnvironment::Mainnet,
        "https://api.derive.xyz/v3",
        "wss://api.derive.xyz/v3/ws"
    )]
    #[case(
        DeriveEnvironment::Testnet,
        "https://testnet.api.derive.xyz/v3",
        "wss://testnet.api.derive.xyz/v3/ws"
    )]
    fn test_exec_config_urls(
        #[case] environment: DeriveEnvironment,
        #[case] rest: &str,
        #[case] ws: &str,
    ) {
        let config = DeriveExecutionClientConfig {
            environment,
            ..DeriveExecutionClientConfig::default()
        };

        assert_eq!(config.rest_url(), rest);
        assert_eq!(config.ws_url(), ws);
    }

    #[rstest]
    #[case(DeriveEnvironment::Mainnet)]
    #[case(DeriveEnvironment::Testnet)]
    fn test_config_url_overrides(#[case] environment: DeriveEnvironment) {
        let rest = "https://dedicated.example.com";
        let ws = "wss://dedicated.example.com/ws";

        let data = DeriveDataClientConfig {
            environment,
            base_url_rest: Some(rest.into()),
            base_url_ws: Some(ws.into()),
            ..DeriveDataClientConfig::default()
        };

        let execution = DeriveExecutionClientConfig {
            environment,
            base_url_rest: Some(rest.into()),
            base_url_ws: Some(ws.into()),
            ..DeriveExecutionClientConfig::default()
        };

        assert_eq!(data.rest_url(), rest);
        assert_eq!(data.ws_url(), ws);
        assert_eq!(execution.rest_url(), rest);
        assert_eq!(execution.ws_url(), ws);
    }

    #[rstest]
    fn test_exec_config_defaults() {
        let config = DeriveExecutionClientConfig::default();
        assert!(!config.cancel_on_disconnect);
        assert_eq!(config.environment, DeriveEnvironment::Mainnet);
        assert_eq!(config.http_timeout_secs, 10);
        assert_eq!(config.max_retries, 3);
        assert!(config.max_matching_requests_per_second.is_none());
        assert!(
            config
                .max_per_instrument_matching_requests_per_second
                .is_none()
        );
        assert!(!config.has_credentials());
    }

    #[rstest]
    #[case::enabled_maximum(true, 900, true)]
    #[case::enabled_too_long(true, 901, false)]
    #[case::disabled_long_expiry(false, 901, true)]
    fn test_exec_config_cancel_on_disconnect_signature_expiry(
        #[case] enabled: bool,
        #[case] expiry_secs: u64,
        #[case] valid: bool,
    ) {
        let config = DeriveExecutionClientConfig::builder()
            .cancel_on_disconnect(enabled)
            .signature_expiry_secs(expiry_secs)
            .max_fee_per_contract(Decimal::ONE)
            .build();
        let result = config.validate();
        let decoded: DeriveExecutionClientConfig =
            serde_json::from_value(serde_json::to_value(&config).unwrap()).unwrap();

        assert_eq!(decoded.cancel_on_disconnect, enabled);
        assert_eq!(decoded.signature_expiry_secs, expiry_secs);
        assert_eq!(result.is_ok(), valid);

        if !valid {
            assert_eq!(
                result.unwrap_err().to_string(),
                "cancel_on_disconnect requires signature_expiry_secs at most 900 seconds"
            );
        }
    }

    #[rstest]
    fn test_exec_config_has_credentials_requires_all_three_fields() {
        let mut config = DeriveExecutionClientConfig {
            wallet_address: Some("0x1234".to_string()),
            ..DeriveExecutionClientConfig::default()
        };

        assert!(!config.has_credentials());

        config.session_key = Some("0xabcd".into());
        assert!(!config.has_credentials());

        config.subaccount_id = Some(1);
        assert!(config.has_credentials());
    }

    #[rstest]
    fn test_exec_config_has_credentials_rejects_blank_strings() {
        let config = DeriveExecutionClientConfig {
            wallet_address: Some("   ".to_string()),
            session_key: Some("0xabcd".into()),
            subaccount_id: Some(1),
            ..DeriveExecutionClientConfig::default()
        };

        assert!(!config.has_credentials());
    }

    #[rstest]
    fn test_exec_config_debug_redacts_session_key() {
        // Use a low-entropy sentinel rather than a hex private key so the
        // assertion exercises Debug-redaction without tripping the secrets
        // scanner on a synthetic test value. The redaction logic is
        // string-content-agnostic.
        let session_key = "FAKE_SESSION_KEY_SENTINEL";

        let config = DeriveExecutionClientConfig {
            wallet_address: Some("0xWALLET".to_string()),
            session_key: Some(session_key.into()),
            subaccount_id: Some(42),
            ..DeriveExecutionClientConfig::default()
        };

        let debug = format!("{config:?}");
        assert!(debug.contains("redacted"));
        assert!(!debug.contains(session_key));
        assert!(debug.contains("0xWALLET"));
        assert!(debug.contains("42"));
    }

    #[rstest]
    fn test_exec_config_debug_omits_session_key_marker_when_unset() {
        let config = DeriveExecutionClientConfig::default();
        let debug = format!("{config:?}");
        assert!(!debug.contains("redacted"));
        assert!(debug.contains("session_key: None"));
    }

    #[rstest]
    #[case::trimmed(vec!["BTC", "ETH", " BTC "], true)]
    #[case::distinct(vec![" ETH ", "BTC"], false)]
    fn test_currencies_normalized_uniqueness(#[case] values: Vec<&str>, #[case] duplicate: bool) {
        let currencies: Vec<_> = values.into_iter().map(str::to_string).collect();

        let config = DeriveDataClientConfig {
            currencies: currencies.clone(),
            ..Default::default()
        };

        let expected = if duplicate {
            Err(ConfigError::duplicate("currencies", None))
        } else {
            Ok(())
        };

        let result = config.validate();
        assert_eq!(result, expected);
        assert_eq!(config.currencies, currencies);
    }
}
