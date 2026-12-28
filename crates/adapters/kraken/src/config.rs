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

//! Configuration types for Kraken data and execution clients.

use std::fmt::Debug;

#[cfg(test)]
use nautilus_core::string::secret::REDACTED;
use nautilus_core::string::secret::SecretString;
use nautilus_live::book::DEFAULT_BOOK_SNAPSHOT_TIMEOUT_SECS;
use nautilus_model::{enums::AccountType, identifiers::AccountId};
use nautilus_network::{url_origin, websocket::TransportBackend};
use serde::{Deserialize, Serialize};

use crate::common::{
    enums::{KrakenEnvironment, KrakenProductType},
    urls::{get_kraken_http_base_url, get_kraken_ws_private_url, get_kraken_ws_public_url},
};

/// Configuration for the Kraken data client.
#[derive(Clone, Serialize, Deserialize, bon::Builder)]
#[serde(default, deny_unknown_fields)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.adapters.kraken", from_py_object)
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.adapters.kraken")
)]
pub struct KrakenDataClientConfig {
    pub api_key: Option<SecretString>,
    pub api_secret: Option<SecretString>,
    #[builder(default = KrakenProductType::Spot)]
    pub product_type: KrakenProductType,
    #[builder(default = KrakenEnvironment::Live)]
    pub environment: KrakenEnvironment,
    pub base_url: Option<String>,
    /// Override for the public WebSocket URL. Live Futures needs a Unified WebSocket endpoint.
    pub ws_public_url: Option<String>,
    pub ws_private_url: Option<String>,
    /// Override for the L3 WebSocket URL. Defaults to `wss://ws-l3.kraken.com/v2`.
    pub ws_l3_url: Option<String>,
    /// Optional proxy URL for HTTP and WebSocket transports.
    pub proxy_url: Option<SecretString>,
    /// Validate Kraken's CRC32 checksum on each L3 update.
    #[builder(default = true)]
    pub validate_l3_checksum: bool,
    /// Validate Kraken's CRC32 checksum on each Spot and live Futures L2 `book` snapshot and update.
    #[builder(default = true)]
    pub validate_l2_checksum: bool,
    #[builder(default = 30)]
    pub timeout_secs: u64,
    #[builder(default = 30)]
    pub heartbeat_interval_secs: u64,
    /// Idle timeout (milliseconds) for the spot v2 WebSocket.
    ///
    /// If no application data (any text or binary frame) is received within this
    /// window, the connection is treated as dead and the client reconnects and
    /// resubscribes. This recovers from a backend that acknowledges a
    /// subscription but never attaches the data fan-out: the socket stays open
    /// with no close frame or transport error, so nothing else detects it.
    ///
    /// Kraken sends a `heartbeat` text frame once per second while at least one
    /// subscription is active, so a live subscribed connection resets this timer
    /// well within the window. Note the client's keepalive `ping` is answered
    /// with a `pong` *text* frame, which also resets the timer roughly every
    /// `heartbeat_interval_secs`; the default below is therefore kept short
    /// enough to rely on the 1/s heartbeats rather than the keepalive, which
    /// assumes the connection carries at least one subscription. A connection
    /// held open without any subscription should disable this (`0`) or raise it
    /// above `heartbeat_interval_secs`.
    ///
    /// `0` disables the idle timeout.
    #[builder(default = 10_000)]
    pub ws_idle_timeout_ms: u64,
    pub max_requests_per_second: Option<u32>,
    #[builder(default)]
    pub transport_backend: TransportBackend,
    /// Time to wait for a book snapshot in seconds. Zero disables snapshot deadlines.
    #[builder(default = DEFAULT_BOOK_SNAPSHOT_TIMEOUT_SECS)]
    pub book_snapshot_timeout_secs: u64,
}

impl Debug for KrakenDataClientConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(KrakenDataClientConfig))
            .field("api_key", &self.api_key)
            .field("api_secret", &self.api_secret)
            .field("product_type", &self.product_type)
            .field("environment", &self.environment)
            .field("base_url", &self.base_url.as_deref().map(url_origin))
            .field(
                "ws_public_url",
                &self.ws_public_url.as_deref().map(url_origin),
            )
            .field(
                "ws_private_url",
                &self.ws_private_url.as_deref().map(url_origin),
            )
            .field("ws_l3_url", &self.ws_l3_url.as_deref().map(url_origin))
            .field("proxy_url", &self.proxy_url)
            .field("validate_l3_checksum", &self.validate_l3_checksum)
            .field("validate_l2_checksum", &self.validate_l2_checksum)
            .field("timeout_secs", &self.timeout_secs)
            .field("heartbeat_interval_secs", &self.heartbeat_interval_secs)
            .field("ws_idle_timeout_ms", &self.ws_idle_timeout_ms)
            .field("max_requests_per_second", &self.max_requests_per_second)
            .field("transport_backend", &self.transport_backend)
            .field(
                "book_snapshot_timeout_secs",
                &self.book_snapshot_timeout_secs,
            )
            .finish()
    }
}

#[cfg(feature = "python")]
nautilus_core::impl_pyo3_config_getters!(KrakenDataClientConfig {
    product_type: KrakenProductType,
    environment: KrakenEnvironment,
    base_url: Option<String>,
    validate_l3_checksum: bool,
    validate_l2_checksum: bool,
    timeout_secs: u64,
    heartbeat_interval_secs: u64,
    ws_idle_timeout_ms: u64,
    max_requests_per_second: Option<u32>,
    transport_backend: TransportBackend,
    book_snapshot_timeout_secs: u64,
});

impl Default for KrakenDataClientConfig {
    fn default() -> Self {
        Self::builder().build()
    }
}

impl KrakenDataClientConfig {
    /// Validates config invariants.
    ///
    /// # Errors
    ///
    /// Returns an error if the demo environment is used for Spot.
    pub fn validate(&self) -> anyhow::Result<()> {
        validate_product_environment(self.product_type, self.environment)
    }

    /// Returns true if both API key and secret are set.
    pub fn has_api_credentials(&self) -> bool {
        self.api_key.is_some() && self.api_secret.is_some()
    }

    /// Returns the HTTP base URL for the configured product type and environment.
    pub fn http_base_url(&self) -> String {
        self.base_url.clone().unwrap_or_else(|| {
            get_kraken_http_base_url(self.product_type, self.environment).to_string()
        })
    }

    /// Returns the public WebSocket URL for the configured product type and environment.
    pub fn ws_public_url(&self) -> String {
        self.ws_public_url.clone().unwrap_or_else(|| {
            get_kraken_ws_public_url(self.product_type, self.environment).to_string()
        })
    }

    /// Returns the private WebSocket URL for the configured product type and environment.
    pub fn ws_private_url(&self) -> String {
        self.ws_private_url.clone().unwrap_or_else(|| {
            get_kraken_ws_private_url(self.product_type, self.environment).to_string()
        })
    }

    /// Returns the L3 WebSocket URL for the configured environment.
    pub fn ws_l3_url(&self) -> String {
        self.ws_l3_url
            .clone()
            .unwrap_or_else(|| crate::common::consts::KRAKEN_SPOT_WS_L3_URL.to_string())
    }
}

/// Configuration for the Kraken execution client.
#[derive(Clone, Serialize, Deserialize, bon::Builder)]
#[serde(default, deny_unknown_fields)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.adapters.kraken", from_py_object)
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.adapters.kraken")
)]
pub struct KrakenExecutionClientConfig {
    #[builder(default = AccountId::from("KRAKEN-001"))]
    pub account_id: AccountId,
    #[builder(default)]
    pub api_key: SecretString,
    #[builder(default)]
    pub api_secret: SecretString,
    #[builder(default = KrakenProductType::Spot)]
    pub product_type: KrakenProductType,
    #[builder(default = KrakenEnvironment::Live)]
    pub environment: KrakenEnvironment,
    pub base_url: Option<String>,
    pub ws_url: Option<String>,
    /// Optional proxy URL for HTTP and WebSocket transports.
    pub proxy_url: Option<SecretString>,
    #[builder(default = 30)]
    pub timeout_secs: u64,
    #[builder(default = 30)]
    pub heartbeat_interval_secs: u64,
    /// Optional WebSocket authentication timeout (seconds), defaulting to
    /// `AUTHENTICATION_TIMEOUT_SECS` when unset (Kraken Futures login).
    pub auth_timeout_secs: Option<u64>,
    pub max_requests_per_second: Option<u32>,
    /// Maximum retry attempts for retryable REST requests.
    #[builder(default = 3)]
    pub max_retries: u32,
    #[builder(default)]
    pub transport_backend: TransportBackend,

    /// Account type for spot trading (`Cash` or `Margin`).
    ///
    /// When set to `Margin`, the adapter calls `TradeBalance` for margin reporting
    /// and `OpenPositions` for position reconciliation.
    /// Per-order leverage is set via `SubmitOrder.params["leverage"]` (u16 multiplier).
    #[builder(default = AccountType::Cash)]
    pub spot_account_type: AccountType,

    /// Default leverage multiplier for spot margin orders when not overridden per-order.
    ///
    /// Sent as `"N:1"` to Kraken (e.g., `3` becomes `"3:1"`).
    /// Valid tiers per pair are in `AssetPairInfo.leverage_buy` / `leverage_sell`.
    /// `None` means cash orders (no leverage field sent).
    pub default_leverage: Option<u16>,

    /// Whether to generate `PositionStatusReport`s from spot wallet balances.
    ///
    /// Set `true` for spot-only (cash) accounts that need position tracking from
    /// balance snapshots. For margin accounts leave `false`; positions are
    /// reconciled via `OpenPositions` instead.
    #[builder(default = false)]
    pub use_spot_position_reports: bool,

    /// Quote currency used for synthetic spot position reports.
    ///
    /// Only relevant when `use_spot_position_reports` is `true`. The bulk read reports only
    /// instruments quoted in this currency, and the client declares bulk position coverage for
    /// exactly those, so an instrument quoted in anything else is never reconciled to flat from
    /// a missing report.
    #[builder(default = "USDT".to_string())]
    pub spot_positions_quote_currency: String,

    /// Summary-display asset for `TradeBalance` margin metrics.
    ///
    /// Controls the denomination of equity, free margin, used margin, and other
    /// summary figures returned by Kraken's `TradeBalance` endpoint (e.g. `"ZUSD"`,
    /// `"ZGBP"`, `"ZEUR"`, `"USDT"`). `None` lets Kraken default to `ZUSD`.
    /// Display-only: Kraken converts internally; per-position figures from
    /// `OpenPositions` remain in the traded pair's quote currency.
    pub margin_balance_asset: Option<String>,

    /// Use WebSocket v2 for order submission, modification, and cancellation.
    ///
    /// When `true` (default), `submit_order`, `modify_order`, `cancel_order`,
    /// and `submit_order_list` route through the authenticated WebSocket
    /// connection when active, falling back to REST when the WebSocket is
    /// inactive. When `false`, all order operations use REST only.
    #[builder(default = true)]
    pub use_ws_trade: bool,

    /// Timeout in seconds for WebSocket order responses.
    ///
    /// Timeouts preserve request correlation until a matching response or shutdown,
    /// without emitting a terminal event. `submit_order` and `submit_order_list`
    /// also send a best-effort compensating cancel.
    #[builder(default = 5)]
    pub ws_request_timeout_secs: u64,
}

impl Debug for KrakenExecutionClientConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(KrakenExecutionClientConfig))
            .field("account_id", &self.account_id)
            .field("api_key", &self.api_key)
            .field("api_secret", &self.api_secret)
            .field("product_type", &self.product_type)
            .field("environment", &self.environment)
            .field("base_url", &self.base_url.as_deref().map(url_origin))
            .field("ws_url", &self.ws_url.as_deref().map(url_origin))
            .field("proxy_url", &self.proxy_url)
            .field("timeout_secs", &self.timeout_secs)
            .field("heartbeat_interval_secs", &self.heartbeat_interval_secs)
            .field("auth_timeout_secs", &self.auth_timeout_secs)
            .field("max_requests_per_second", &self.max_requests_per_second)
            .field("max_retries", &self.max_retries)
            .field("transport_backend", &self.transport_backend)
            .field("spot_account_type", &self.spot_account_type)
            .field("default_leverage", &self.default_leverage)
            .field("use_spot_position_reports", &self.use_spot_position_reports)
            .field(
                "spot_positions_quote_currency",
                &self.spot_positions_quote_currency,
            )
            .field("margin_balance_asset", &self.margin_balance_asset)
            .field("use_ws_trade", &self.use_ws_trade)
            .field("ws_request_timeout_secs", &self.ws_request_timeout_secs)
            .finish()
    }
}

#[cfg(feature = "python")]
nautilus_core::impl_pyo3_config_getters!(KrakenExecutionClientConfig {
    account_id: AccountId,
    product_type: KrakenProductType,
    environment: KrakenEnvironment,
    base_url: Option<String>,
    timeout_secs: u64,
    heartbeat_interval_secs: u64,
    auth_timeout_secs: Option<u64>,
    max_requests_per_second: Option<u32>,
    max_retries: u32,
    spot_account_type: AccountType,
    default_leverage: Option<u16>,
    use_spot_position_reports: bool,
    spot_positions_quote_currency: String,
    margin_balance_asset: Option<String>,
    use_ws_trade: bool,
    ws_request_timeout_secs: u64,
    transport_backend: TransportBackend,
});

impl Default for KrakenExecutionClientConfig {
    fn default() -> Self {
        Self::builder().build()
    }
}

impl KrakenExecutionClientConfig {
    /// Returns the HTTP base URL for the configured product type and environment.
    pub fn http_base_url(&self) -> String {
        self.base_url.clone().unwrap_or_else(|| {
            get_kraken_http_base_url(self.product_type, self.environment).to_string()
        })
    }

    /// Returns the WebSocket URL for the configured product type and environment.
    pub fn ws_url(&self) -> String {
        self.ws_url.clone().unwrap_or_else(|| {
            get_kraken_ws_private_url(self.product_type, self.environment).to_string()
        })
    }

    /// Validates config invariants.
    ///
    /// # Errors
    ///
    /// Returns an error if `default_leverage` is set on a Cash account or the demo environment is
    /// used for Spot.
    pub fn validate(&self) -> anyhow::Result<()> {
        validate_product_environment(self.product_type, self.environment)?;

        if self.default_leverage.is_some() && self.spot_account_type == AccountType::Cash {
            anyhow::bail!("default_leverage requires spot_account_type=Margin");
        }

        Ok(())
    }
}

fn validate_product_environment(
    product_type: KrakenProductType,
    environment: KrakenEnvironment,
) -> anyhow::Result<()> {
    if product_type == KrakenProductType::Spot && environment == KrakenEnvironment::Demo {
        anyhow::bail!("Kraken Spot does not support the demo environment");
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, rc::Rc};

    use nautilus_common::cache::Cache;
    use nautilus_live::ExecutionClientCore;
    use nautilus_model::{
        enums::OmsType,
        identifiers::{ClientId, TraderId, Venue},
    };
    use rstest::rstest;

    use super::*;
    use crate::{
        data::{KrakenFuturesDataClient, KrakenSpotDataClient},
        execution::{KrakenFuturesExecutionClient, KrakenSpotExecutionClient},
        websocket::spot_v2::client::KrakenSpotWebSocketClient,
    };

    const DATA_API_KEY: &str = "data-api-key-sentinel";
    const DATA_API_SECRET: &str = "data-api-secret-sentinel";
    const EXEC_API_KEY: &str = "exec-api-key-sentinel";
    const EXEC_API_SECRET: &str = "exec-api-secret-sentinel";

    #[rstest]
    fn test_data_config_debug_redacts_credentials() {
        let config = KrakenDataClientConfig {
            api_key: Some(DATA_API_KEY.into()),
            api_secret: Some(DATA_API_SECRET.into()),
            product_type: KrakenProductType::Futures,
            timeout_secs: 41,
            ..Default::default()
        };

        let debug_output = format!("{config:?}");
        let api_key_marker = format!("api_key: Some({REDACTED})");
        let api_secret_marker = format!("api_secret: Some({REDACTED})");

        assert!(!debug_output.contains(DATA_API_KEY));
        assert!(!debug_output.contains(DATA_API_SECRET));
        assert!(debug_output.contains(&api_key_marker));
        assert!(debug_output.contains(&api_secret_marker));
        assert!(debug_output.contains("product_type: Futures"));
        assert!(debug_output.contains("timeout_secs: 41"));
    }

    #[rstest]
    fn test_exec_config_debug_redacts_credentials() {
        let config = KrakenExecutionClientConfig {
            api_key: EXEC_API_KEY.into(),
            api_secret: EXEC_API_SECRET.into(),
            product_type: KrakenProductType::Futures,
            timeout_secs: 43,
            base_url: Some(
                "https://SYN-user:SYN-password@api.example.com:8443/SYN-path?token=SYN-query"
                    .to_string(),
            ),
            ws_url: Some(
                "wss://SYN-user:SYN-password@stream.example.com:9443/SYN-path?token=SYN-query"
                    .to_string(),
            ),
            ..Default::default()
        };

        let debug_output = format!("{config:?}");
        let api_key_marker = format!("api_key: {REDACTED}");
        let api_secret_marker = format!("api_secret: {REDACTED}");

        assert!(!debug_output.contains(EXEC_API_KEY));
        assert!(!debug_output.contains(EXEC_API_SECRET));
        assert!(debug_output.contains(&api_key_marker));
        assert!(debug_output.contains(&api_secret_marker));
        assert!(debug_output.contains("product_type: Futures"));
        assert!(debug_output.contains("timeout_secs: 43"));
        assert!(debug_output.contains("base_url: Some(\"https://api.example.com:8443\")"));
        assert!(debug_output.contains("ws_url: Some(\"wss://stream.example.com:9443\")"));
        assert!(!debug_output.contains("SYN-"));
    }

    #[rstest]
    fn test_exec_config_ws_trade_defaults() {
        let cfg = KrakenExecutionClientConfig::default();
        assert!(cfg.use_ws_trade);
        assert_eq!(cfg.ws_request_timeout_secs, 5);
        assert_eq!(cfg.max_retries, 3);
    }

    #[rstest]
    fn test_exec_config_max_retries_serde_round_trip() {
        let config = KrakenExecutionClientConfig {
            max_retries: 0,
            ..Default::default()
        };

        let serialized = serde_json::to_string(&config).unwrap();
        let deserialized: KrakenExecutionClientConfig = serde_json::from_str(&serialized).unwrap();

        assert_eq!(deserialized.max_retries, 0);
    }

    #[rstest]
    fn test_data_config_toml_minimal() {
        let config: KrakenDataClientConfig = toml::from_str(
            r#"
product_type = "spot"
environment = "live"
timeout_secs = 45
validate_l3_checksum = false
"#,
        )
        .unwrap();

        assert_eq!(config.product_type, KrakenProductType::Spot);
        assert_eq!(config.environment, KrakenEnvironment::Live);
        assert_eq!(config.timeout_secs, 45);
        assert!(!config.validate_l3_checksum);
    }

    #[rstest]
    fn test_data_config_ws_idle_timeout_default() {
        let config = KrakenDataClientConfig::default();
        assert_eq!(config.ws_idle_timeout_ms, 10_000);
    }

    #[rstest]
    fn test_data_config_ws_idle_timeout_override() {
        let config: KrakenDataClientConfig = toml::from_str("ws_idle_timeout_ms = 0").unwrap();

        assert_eq!(config.ws_idle_timeout_ms, 0);
    }

    #[rstest]
    #[case::default("", 10)]
    #[case::disabled("book_snapshot_timeout_secs = 0", 0)]
    #[case::configured("book_snapshot_timeout_secs = 37", 37)]
    fn test_data_config_book_snapshot_timeout(#[case] input: &str, #[case] expected: u64) {
        let config: KrakenDataClientConfig = toml::from_str(input).unwrap();

        assert_eq!(config.book_snapshot_timeout_secs, expected);
    }

    #[rstest]
    fn test_exec_config_toml_empty_uses_defaults() {
        let config: KrakenExecutionClientConfig = toml::from_str("").unwrap();
        let expected = KrakenExecutionClientConfig::default();
        assert_eq!(config.account_id, expected.account_id);
        assert_eq!(config.product_type, expected.product_type);
        assert_eq!(config.environment, expected.environment);
        assert_eq!(config.timeout_secs, expected.timeout_secs);
        assert_eq!(config.max_retries, 3);
        assert_eq!(config.spot_account_type, expected.spot_account_type);
        assert_eq!(
            config.use_spot_position_reports,
            expected.use_spot_position_reports,
        );
        assert_eq!(config.use_ws_trade, expected.use_ws_trade);
        assert_eq!(config.transport_backend, expected.transport_backend);
    }

    #[rstest]
    #[case::spot(false)]
    #[case::futures(true)]
    fn test_data_constructor_rejects_invalid_config(#[case] futures: bool) {
        let config = KrakenDataClientConfig {
            product_type: KrakenProductType::Spot,
            environment: KrakenEnvironment::Demo,
            ..Default::default()
        };

        let expected = config.validate().unwrap_err().to_string();
        let client_id = ClientId::from("KRAKEN");
        let error = if futures {
            KrakenFuturesDataClient::new(client_id, config).err()
        } else {
            KrakenSpotDataClient::new(client_id, config).err()
        }
        .expect("invalid config must fail before client setup");

        assert_eq!(error.to_string(), expected);
    }

    #[rstest]
    #[case::plain(false)]
    #[case::level3(true)]
    fn test_websocket_constructor_rejects_invalid_config(#[case] level3: bool) {
        let config = KrakenDataClientConfig {
            product_type: KrakenProductType::Spot,
            environment: KrakenEnvironment::Demo,
            ..Default::default()
        };

        let expected = config.validate().unwrap_err().to_string();
        let cancellation_token = tokio_util::sync::CancellationToken::new();
        let result = if level3 {
            KrakenSpotWebSocketClient::l3(config, cancellation_token, None)
        } else {
            KrakenSpotWebSocketClient::new(config, cancellation_token, None)
        };

        let error = result.unwrap_err();

        assert_eq!(error.to_string(), expected);
    }

    #[rstest]
    #[case::spot(false)]
    #[case::futures(true)]
    fn test_execution_constructor_rejects_invalid_config(#[case] futures: bool) {
        let config = KrakenExecutionClientConfig {
            product_type: KrakenProductType::Spot,
            environment: KrakenEnvironment::Demo,
            ..Default::default()
        };

        let expected = config.validate().unwrap_err().to_string();

        let core = ExecutionClientCore::new(
            TraderId::from("TESTER-001"),
            ClientId::from("KRAKEN"),
            Venue::from("KRAKEN"),
            OmsType::Netting,
            config.account_id,
            AccountType::Margin,
            None,
            Rc::new(RefCell::new(Cache::default())),
        );

        let error = if futures {
            KrakenFuturesExecutionClient::new(core, config).err()
        } else {
            KrakenSpotExecutionClient::new(core, config).err()
        }
        .expect("invalid config must fail before credentials or client setup");

        assert_eq!(error.to_string(), expected);
    }
}
