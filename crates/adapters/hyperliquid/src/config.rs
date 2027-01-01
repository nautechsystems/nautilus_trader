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

//! Configuration structures for the Hyperliquid adapter.

#[cfg(test)]
use nautilus_core::string::secret::REDACTED;
use nautilus_core::string::secret::SecretString;
use nautilus_live::{book::DEFAULT_BOOK_SNAPSHOT_TIMEOUT_SECS, config::InstrumentProviderConfig};
use nautilus_model::identifiers::AccountId;
use nautilus_network::websocket::TransportBackend;
use serde::{Deserialize, Serialize};
use strum::IntoEnumIterator;

use crate::common::{
    consts::{info_url, ws_url},
    enums::{HyperliquidEnvironment, HyperliquidProductType},
};

/// Venue source for the shared Hyperliquid order book.
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    PartialEq,
    Eq,
    strum::AsRefStr,
    strum::EnumString,
    Serialize,
    Deserialize,
)]
pub enum HyperliquidBookFeed {
    /// Documented full-snapshot feed.
    #[default]
    #[serde(rename = "l2Book")]
    #[strum(serialize = "l2Book")]
    L2Book,
    /// Compact snapshot/update feed used by the web application.
    #[serde(rename = "l2")]
    #[strum(serialize = "l2")]
    L2,
}

/// Configuration for the Hyperliquid data client.
///
/// The `stale_stream_*` options control the stream health monitor. With recovery
/// enabled, the monitor warns on the first stale check and acts once per recovery
/// cooldown while the stream remains stale.
///
/// Stale compact `l2` books, including depth-only, and stale `l2Book` streams with
/// delta subscriptions, including depth that shares those streams, use per-book
/// recovery. The client resubscribes until a fresh snapshot arrives.
///
/// Stale depth-only `l2Book` streams and stale BBO streams receive targeted
/// resubscriptions. `l2Book` resubscriptions preserve the original precision options.
/// The client requests a full WebSocket reconnect after
/// `stale_stream_max_targeted_resubscribes` attempts without fresh data. Fresh data
/// resets the recovery ladder.
///
/// See [Stream health and recovery](https://nautilustrader.io/docs/nightly/integrations/hyperliquid/#stream-health-and-recovery)
/// in the Hyperliquid integration guide.
#[derive(Clone, Debug, Serialize, Deserialize, bon::Builder)]
#[serde(default, deny_unknown_fields)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.adapters.hyperliquid", from_py_object)
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.adapters.hyperliquid")
)]
pub struct HyperliquidDataClientConfig {
    /// Optional private key for authenticated endpoints.
    pub private_key: Option<SecretString>,
    /// The target environment (mainnet or testnet).
    #[builder(default)]
    pub environment: HyperliquidEnvironment,
    /// Override for the HTTP info URL.
    pub base_url_http: Option<String>,
    /// Override for the WebSocket URL.
    pub base_url_ws: Option<String>,
    /// Order book source, fixed for the client lifetime (`l2Book` by default).
    #[builder(default)]
    pub book_feed: HyperliquidBookFeed,
    /// Optional proxy URL for HTTP and WebSocket transports.
    pub proxy_url: Option<SecretString>,
    /// HTTP timeout in seconds.
    ///
    /// Also bounds each complete instrument request, including time queued behind another refresh.
    #[builder(default = 60)]
    pub http_timeout_secs: u64,
    /// WebSocket timeout in seconds.
    #[builder(default = 30)]
    pub ws_timeout_secs: u64,
    /// Receive-age threshold in seconds for warning about stale market-data streams.
    /// Choose a value above the instrument's expected quiet period.
    /// Set to 0 to disable the stream health monitor.
    #[builder(default = 120)]
    pub stale_stream_receive_timeout_secs: u64,
    /// Interval in seconds for running market-data stream health checks.
    /// Set to 0 to disable the stream health monitor.
    #[builder(default = 15)]
    pub stream_health_check_interval_secs: u64,
    /// Cooldown in seconds between stale warnings for the same market-data stream.
    #[builder(default = 60)]
    pub stale_stream_warning_cooldown_secs: u64,
    /// Enables automated stale-stream recovery. Off by default: the stream health
    /// monitor warns only and never changes subscriptions.
    #[builder(default = false)]
    pub stale_stream_recovery_enabled: bool,
    /// Cooldown in seconds between recovery actions for the same market-data stream.
    /// Must be positive for recovery to run.
    #[builder(default = 120)]
    pub stale_stream_recovery_cooldown_secs: u64,
    /// Number of targeted resubscribe attempts before requesting a full WebSocket reconnect
    /// for a stale depth-only `l2Book` stream or a stale BBO stream.
    #[builder(default = 3)]
    pub stale_stream_max_targeted_resubscribes: u32,
    /// Maximum time to wait for an initial, post-reconnect, or recovery order book
    /// snapshot in seconds.
    ///
    /// Set to 0 to disable snapshot deadlines.
    #[builder(default = DEFAULT_BOOK_SNAPSHOT_TIMEOUT_SECS)]
    pub book_snapshot_timeout_secs: u64,
    /// Interval for refreshing instruments in minutes.
    ///
    /// Set to 0 to disable the periodic refresh.
    #[builder(default = 60)]
    pub update_instruments_interval_mins: u64,
    /// WebSocket transport backend (`Sockudo` by default; `Tungstenite` when
    /// the `transport-sockudo` feature is disabled).
    #[builder(default)]
    pub transport_backend: TransportBackend,
    /// Filters that select the data client's instrument universe.
    #[builder(default)]
    pub instrument_provider: InstrumentProviderConfig,
}

#[cfg(feature = "python")]
nautilus_core::impl_pyo3_config_getters!(HyperliquidDataClientConfig {
    environment: HyperliquidEnvironment,
    base_url_http: Option<String>,
    base_url_ws: Option<String>,
    http_timeout_secs: u64,
    ws_timeout_secs: u64,
    update_instruments_interval_mins: u64,
    transport_backend: TransportBackend,
    stale_stream_receive_timeout_secs: u64,
    stream_health_check_interval_secs: u64,
    stale_stream_warning_cooldown_secs: u64,
    stale_stream_recovery_enabled: bool,
    stale_stream_recovery_cooldown_secs: u64,
    stale_stream_max_targeted_resubscribes: u32,
    book_snapshot_timeout_secs: u64,
    instrument_provider: InstrumentProviderConfig,
});

impl Default for HyperliquidDataClientConfig {
    fn default() -> Self {
        Self::builder().build()
    }
}

impl HyperliquidDataClientConfig {
    /// Creates a new configuration with default settings.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns `true` when private key is populated and non-empty.
    #[must_use]
    pub fn has_credentials(&self) -> bool {
        self.private_key
            .as_ref()
            .map(SecretString::expose_secret)
            .is_some_and(|s| !s.trim().is_empty())
    }

    /// Returns the WebSocket URL, respecting the environment and overrides.
    #[must_use]
    pub fn ws_url(&self) -> String {
        self.base_url_ws
            .clone()
            .unwrap_or_else(|| ws_url(self.environment).to_string())
    }

    /// Returns the HTTP info URL, respecting the environment and overrides.
    #[must_use]
    pub fn http_url(&self) -> String {
        self.base_url_http
            .clone()
            .unwrap_or_else(|| info_url(self.environment).to_string())
    }
}

/// Configuration for the Hyperliquid execution client.
#[derive(Clone, Debug, Serialize, Deserialize, bon::Builder)]
#[serde(default, deny_unknown_fields)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.adapters.hyperliquid", from_py_object)
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.adapters.hyperliquid")
)]
pub struct HyperliquidExecutionClientConfig {
    /// Products covered by order commands, private reports, and reconciliation.
    /// Defaults to all products. Account balances remain account-wide.
    #[builder(default = HyperliquidProductType::iter().collect())]
    pub product_types: Vec<HyperliquidProductType>,
    /// Account identifier for the execution client.
    #[builder(default = AccountId::from("HYPERLIQUID-001"))]
    pub account_id: AccountId,
    /// Private key for signing transactions.
    ///
    /// If not provided, falls back to environment variable:
    /// - Mainnet: `HYPERLIQUID_PK`
    /// - Testnet: `HYPERLIQUID_TESTNET_PK`
    pub private_key: Option<SecretString>,
    /// Optional vault address for vault operations.
    ///
    /// If not provided, falls back to environment variable:
    /// - Mainnet: `HYPERLIQUID_VAULT`
    /// - Testnet: `HYPERLIQUID_TESTNET_VAULT`
    pub vault_address: Option<String>,
    /// Optional main account address when using an agent wallet (API sub-key).
    /// When set, used for balance queries, position reports, and WS subscriptions
    /// instead of the address derived from the private key.
    ///
    /// If not provided and no explicit vault address is set, falls back to
    /// the `HYPERLIQUID_ACCOUNT_ADDRESS` environment variable.
    pub account_address: Option<String>,
    /// The target environment (mainnet or testnet).
    #[builder(default)]
    pub environment: HyperliquidEnvironment,
    /// Override for the HTTP info URL.
    pub base_url_http: Option<String>,
    /// Override for the WebSocket URL.
    pub base_url_ws: Option<String>,
    /// Override for the exchange API URL.
    pub base_url_exchange: Option<String>,
    /// Optional proxy URL for HTTP and WebSocket transports.
    pub proxy_url: Option<SecretString>,
    /// HTTP timeout in seconds.
    #[builder(default = 60)]
    pub http_timeout_secs: u64,
    /// Maximum retries after the initial attempt for read-only HTTP info requests.
    /// Zero disables retries. Does not apply to exchange actions or WebSocket posts.
    #[builder(default = 3)]
    pub max_retries: u32,
    /// Initial full-jitter backoff bound for HTTP info retries, in milliseconds.
    /// Zero disables backoff. A valid `Retry-After` header overrides backoff.
    #[builder(default = 100)]
    pub retry_delay_initial_ms: u64,
    /// Maximum full-jitter backoff bound for HTTP info retries, in milliseconds.
    /// Zero disables backoff. Does not cap a valid `Retry-After` header.
    #[builder(default = 5000)]
    pub retry_delay_max_ms: u64,
    /// When true, normalize order prices to Hyperliquid's decimal and significant-figure limits.
    #[builder(default = true)]
    pub normalize_prices: bool,
    /// Slippage buffer in basis points applied to MARKET orders and
    /// stop-to-limit trigger derivations. Can be overridden per-order via
    /// `SubmitOrder.params["market_order_slippage_bps"]`.
    #[builder(default = 50)]
    pub market_order_slippage_bps: u32,
    /// If true, attach Nautilus builder attribution to eligible mainnet orders.
    #[builder(default = true)]
    pub include_builder_attribution: bool,
    /// WebSocket transport backend (`Sockudo` by default; `Tungstenite` when
    /// the `transport-sockudo` feature is disabled).
    #[builder(default)]
    pub transport_backend: TransportBackend,
    /// Timeout in seconds for WebSocket post trading requests.
    #[builder(default = 10)]
    pub ws_post_timeout_secs: u64,
    /// Poll interval in seconds for `outcomeMeta` settlement detection.
    /// Disabled by default; venue `Settlement` fills drive HIP-4 settlement
    /// through the standard user-fills stream. Keep disabled: metadata inference
    /// can emit closing fills for markets that are still trading.
    #[builder(default = 0)]
    pub outcome_settlement_poll_secs: u64,
    /// Account-wide scheduled-cancel timeout in seconds, at least 15 when set.
    /// Refreshes every third of the timeout while the execution WebSocket is active.
    /// `None` leaves the venue schedule unchanged. Shutdown stops refreshing without clearing it.
    pub scheduled_cancel_timeout_secs: Option<u64>,
    /// Builder dexes covered alongside the default dex for perp execution and reconciliation.
    ///
    /// `None` keeps all builder dexes in scope (`reconciliation_dexes` derives dexes from
    /// cached instruments or recent activity, falling back to all listed builder dexes at the
    /// 2,000-record history cap). An empty list restricts perp coverage and unfiltered sweeps to
    /// the default dex only.
    pub perp_dexes: Option<Vec<String>>,
}

#[cfg(feature = "python")]
nautilus_core::impl_pyo3_config_getters!(HyperliquidExecutionClientConfig {
    product_types: Vec<HyperliquidProductType>,
    account_id: AccountId,
    vault_address: Option<String>,
    account_address: Option<String>,
    environment: HyperliquidEnvironment,
    base_url_http: Option<String>,
    base_url_ws: Option<String>,
    base_url_exchange: Option<String>,
    http_timeout_secs: u64,
    max_retries: u32,
    retry_delay_initial_ms: u64,
    retry_delay_max_ms: u64,
    normalize_prices: bool,
    market_order_slippage_bps: u32,
    include_builder_attribution: bool,
    ws_post_timeout_secs: u64,
    transport_backend: TransportBackend,
    scheduled_cancel_timeout_secs: Option<u64>,
    perp_dexes: Option<Vec<String>>,
});

impl Default for HyperliquidExecutionClientConfig {
    fn default() -> Self {
        Self::builder().build()
    }
}

impl HyperliquidExecutionClientConfig {
    pub(crate) fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            !self.product_types.is_empty(),
            "Execution product_types must not be empty"
        );

        if let Some(timeout_secs) = self.scheduled_cancel_timeout_secs
            && (timeout_secs < 15 || timeout_secs.checked_mul(1_000).is_none())
        {
            anyhow::bail!(
                "scheduled_cancel_timeout_secs must be at least 15 and fit in milliseconds"
            );
        }

        if let Some(dexes) = &self.perp_dexes {
            normalize_perp_dexes(dexes)?;
        }

        Ok(())
    }

    /// Returns `true` when private key is populated and non-empty.
    #[must_use]
    pub fn has_credentials(&self) -> bool {
        self.private_key
            .as_ref()
            .map(SecretString::expose_secret)
            .is_some_and(|s| !s.trim().is_empty())
    }

    /// Returns the WebSocket URL, respecting the environment and overrides.
    #[must_use]
    pub fn ws_url(&self) -> String {
        self.base_url_ws
            .clone()
            .unwrap_or_else(|| ws_url(self.environment).to_string())
    }

    /// Returns the HTTP info URL, respecting the environment and overrides.
    #[must_use]
    pub fn http_url(&self) -> String {
        self.base_url_http
            .clone()
            .unwrap_or_else(|| info_url(self.environment).to_string())
    }
}

pub(crate) fn normalize_perp_dexes(dexes: &[String]) -> anyhow::Result<Vec<String>> {
    let mut normalized = Vec::with_capacity(dexes.len());
    for dex in dexes {
        let trimmed = dex.trim();
        anyhow::ensure!(
            !trimmed.is_empty(),
            "Execution perp_dexes entries must not be empty"
        );
        anyhow::ensure!(
            !trimmed.contains(':'),
            "Execution perp_dexes entries must be builder dex names without ':'"
        );
        normalized.push(trimmed.to_string());
    }
    Ok(normalized)
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    #[rstest]
    fn test_execution_product_scope_default_and_toml() {
        let defaults = HyperliquidExecutionClientConfig::default();
        assert_eq!(
            defaults.product_types,
            vec![
                HyperliquidProductType::Perp,
                HyperliquidProductType::Spot,
                HyperliquidProductType::Outcome,
            ]
        );
        let config: HyperliquidExecutionClientConfig =
            toml::from_str("product_types = ['SPOT']").unwrap();
        assert_eq!(config.product_types, vec![HyperliquidProductType::Spot]);
        config.validate().unwrap();
        let restored: HyperliquidExecutionClientConfig =
            serde_json::from_str(&serde_json::to_string(&config).unwrap()).unwrap();
        assert_eq!(restored.product_types, config.product_types);
    }

    #[rstest]
    fn test_execution_product_scope_rejects_empty() {
        let config = HyperliquidExecutionClientConfig::builder()
            .product_types(vec![])
            .build();
        assert!(
            config
                .validate()
                .unwrap_err()
                .to_string()
                .contains("must not be empty")
        );
    }

    #[rstest]
    fn data_book_feed_defaults_and_round_trips() {
        let default: HyperliquidDataClientConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(default.book_feed, HyperliquidBookFeed::L2Book);
        let compact: HyperliquidDataClientConfig =
            serde_json::from_str(r#"{"book_feed":"l2"}"#).unwrap();
        assert_eq!(compact.book_feed, HyperliquidBookFeed::L2);
        assert_eq!(serde_json::to_value(compact).unwrap()["book_feed"], "l2");
        assert!(
            serde_json::from_str::<HyperliquidDataClientConfig>(r#"{"book_feed":"fast"}"#).is_err()
        );
    }

    #[rstest]
    #[case::disabled(None, true)]
    #[case::zero(Some(0), false)]
    #[case::too_short(Some(14), false)]
    #[case::minimum(Some(15), true)]
    #[case::normal(Some(60), true)]
    #[case::overflow(Some(u64::MAX), false)]
    fn test_exec_config_scheduled_cancel(#[case] timeout_secs: Option<u64>, #[case] valid: bool) {
        let config = HyperliquidExecutionClientConfig {
            scheduled_cancel_timeout_secs: timeout_secs,
            ..Default::default()
        };

        let decoded: HyperliquidExecutionClientConfig =
            serde_json::from_value(serde_json::to_value(&config).unwrap()).unwrap();
        let result = config.validate();

        assert_eq!(decoded.scheduled_cancel_timeout_secs, timeout_secs);
        assert_eq!(result.is_ok(), valid);

        if !valid {
            assert_eq!(
                result.unwrap_err().to_string(),
                "scheduled_cancel_timeout_secs must be at least 15 and fit in milliseconds"
            );
        }
    }

    #[rstest]
    fn test_exec_config_scheduled_cancel_default() {
        let config = HyperliquidExecutionClientConfig::default();
        assert_eq!(config.scheduled_cancel_timeout_secs, None);
    }

    #[rstest]
    fn test_exec_config_default_account_address_is_none() {
        let config = HyperliquidExecutionClientConfig::default();
        assert!(config.account_address.is_none());
    }

    #[rstest]
    fn test_exec_config_with_account_address() {
        let config = HyperliquidExecutionClientConfig {
            account_address: Some("0x1234".to_string()),
            ..HyperliquidExecutionClientConfig::default()
        };
        assert_eq!(config.account_address.as_deref(), Some("0x1234"));
    }

    #[rstest]
    fn test_data_config_toml_minimal() {
        let config: HyperliquidDataClientConfig = toml::from_str(
            r#"
environment = "testnet"
http_timeout_secs = 30
update_instruments_interval_mins = 10
transport_backend = "tungstenite"
"#,
        )
        .unwrap();

        assert_eq!(config.environment, HyperliquidEnvironment::Testnet);
        assert_eq!(config.http_timeout_secs, 30);
        assert_eq!(config.update_instruments_interval_mins, 10);
        assert_eq!(config.transport_backend, TransportBackend::Tungstenite);
        assert_eq!(config.stale_stream_receive_timeout_secs, 120);
        assert_eq!(config.stream_health_check_interval_secs, 15);
        assert_eq!(config.stale_stream_warning_cooldown_secs, 60);
        assert!(!config.stale_stream_recovery_enabled);
        assert_eq!(config.stale_stream_recovery_cooldown_secs, 120);
        assert_eq!(config.stale_stream_max_targeted_resubscribes, 3);
        assert_eq!(config.book_snapshot_timeout_secs, 10);
    }

    #[rstest]
    fn test_data_config_toml_stale_stream_settings() {
        let config: HyperliquidDataClientConfig = toml::from_str(
            "
stale_stream_receive_timeout_secs = 30
stream_health_check_interval_secs = 5
stale_stream_warning_cooldown_secs = 20
stale_stream_recovery_enabled = true
stale_stream_recovery_cooldown_secs = 45
stale_stream_max_targeted_resubscribes = 5
book_snapshot_timeout_secs = 4
",
        )
        .unwrap();

        assert_eq!(config.stale_stream_receive_timeout_secs, 30);
        assert_eq!(config.stream_health_check_interval_secs, 5);
        assert_eq!(config.stale_stream_warning_cooldown_secs, 20);
        assert!(config.stale_stream_recovery_enabled);
        assert_eq!(config.stale_stream_recovery_cooldown_secs, 45);
        assert_eq!(config.stale_stream_max_targeted_resubscribes, 5);
        assert_eq!(config.book_snapshot_timeout_secs, 4);
    }

    #[rstest]
    fn test_exec_config_toml_empty_uses_defaults() {
        let config: HyperliquidExecutionClientConfig = toml::from_str("").unwrap();
        let expected = HyperliquidExecutionClientConfig::default();

        assert_eq!(config.environment, expected.environment);
        assert_eq!(config.http_timeout_secs, expected.http_timeout_secs);
        assert_eq!(config.max_retries, expected.max_retries);
        assert_eq!(config.normalize_prices, expected.normalize_prices);
        assert_eq!(
            config.market_order_slippage_bps,
            expected.market_order_slippage_bps,
        );
        assert_eq!(
            config.include_builder_attribution,
            expected.include_builder_attribution,
        );
        assert_eq!(config.transport_backend, expected.transport_backend);
        assert_eq!(config.ws_post_timeout_secs, expected.ws_post_timeout_secs);
        assert_eq!(
            config.outcome_settlement_poll_secs,
            expected.outcome_settlement_poll_secs,
        );
    }

    #[rstest]
    fn test_exec_config_toml_include_builder_attribution_false() {
        let config: HyperliquidExecutionClientConfig =
            toml::from_str("include_builder_attribution = false").unwrap();

        assert!(!config.include_builder_attribution);
    }

    #[rstest]
    fn test_data_config_debug_redacts_private_key() {
        let config = HyperliquidDataClientConfig {
            private_key: Some(
                "0x0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".into(),
            ),
            ..HyperliquidDataClientConfig::default()
        };
        let debug = format!("{config:?}");

        assert!(debug.contains(REDACTED));
        assert!(!debug.contains("0123456789abcdef"));
    }

    #[rstest]
    fn test_exec_config_debug_redacts_private_key() {
        let config = HyperliquidExecutionClientConfig {
            private_key: Some(
                "0x0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".into(),
            ),
            ..HyperliquidExecutionClientConfig::default()
        };
        let debug = format!("{config:?}");

        assert!(debug.contains(REDACTED));
        assert!(!debug.contains("0123456789abcdef"));
    }

    #[rstest]
    fn test_exec_config_perp_dexes_default_and_toml() {
        let defaults = HyperliquidExecutionClientConfig::default();
        assert_eq!(defaults.perp_dexes, None);

        let default_only: HyperliquidExecutionClientConfig =
            toml::from_str("perp_dexes = []").unwrap();
        assert_eq!(default_only.perp_dexes, Some(Vec::new()));
        default_only.validate().unwrap();

        let builder_dexes: HyperliquidExecutionClientConfig =
            toml::from_str("perp_dexes = ['xyz', 'flx']").unwrap();
        assert_eq!(
            builder_dexes.perp_dexes,
            Some(vec!["xyz".to_string(), "flx".to_string()])
        );
        builder_dexes.validate().unwrap();

        let restored: HyperliquidExecutionClientConfig =
            serde_json::from_str(&serde_json::to_string(&builder_dexes).unwrap()).unwrap();
        assert_eq!(restored.perp_dexes, builder_dexes.perp_dexes);
    }

    #[rstest]
    #[case::empty(vec![String::new()])]
    #[case::whitespace(vec!["  ".to_string()])]
    #[case::colon(vec!["xyz:XYZ100".to_string()])]
    fn test_exec_config_perp_dexes_rejects_invalid_entries(#[case] dexes: Vec<String>) {
        let config = HyperliquidExecutionClientConfig::builder()
            .perp_dexes(dexes)
            .build();
        assert!(config.validate().is_err());
    }
}
