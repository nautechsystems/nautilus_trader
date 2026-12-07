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

//! Configuration for the Aperiodic data client.

use std::fmt::Debug;

use nautilus_core::string::secret::SecretString;
use serde::{Deserialize, Serialize};
use url::{Host, Url};

pub(crate) const API_KEY_HEADER: &str = "X-API-KEY";
const API_KEY_ENV: &str = "APERIODIC_API_KEY";
pub(crate) const REST_URL: &str = "https://aperiodic.io/api/v1";
const WS_URL: &str = "wss://stream.aperiodic.io/v1/stream";

/// Configuration for Aperiodic live data and history.
///
/// When the configuration omits the API key, clients and loaders read `APERIODIC_API_KEY`
/// at construction.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[serde(default, deny_unknown_fields)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.adapters.aperiodic", frozen, from_py_object)
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.adapters.aperiodic")
)]
pub struct AperiodicDataClientConfig {
    /// API key override.
    pub api_key: Option<SecretString>,
    /// Aperiodic REST base URL, including the API version prefix.
    #[builder(default = REST_URL.into())]
    pub base_url_http: String,
    /// Aperiodic WebSocket endpoint.
    #[builder(default = WS_URL.into())]
    pub base_url_ws: String,
    /// Override for the Binance USD-M HTTP origin used to fetch instrument definitions.
    pub base_url_http_binance: Option<String>,
    /// Publish the native instrument on connect and serve definition requests.
    ///
    /// Set this to `false` when the Binance client publishes the same instrument.
    #[builder(default = true)]
    pub publish_instrument: bool,
}

impl Default for AperiodicDataClientConfig {
    fn default() -> Self {
        Self::builder().build()
    }
}

impl Debug for AperiodicDataClientConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(AperiodicDataClientConfig))
            .field("api_key", &self.api_key)
            .field("publish_instrument", &self.publish_instrument)
            .finish_non_exhaustive()
    }
}

pub(crate) fn resolve_api_key(api_key: Option<SecretString>) -> anyhow::Result<SecretString> {
    let api_key = match api_key {
        Some(api_key) => api_key,
        None => std::env::var(API_KEY_ENV)
            .map(SecretString::from)
            .map_err(|_| {
                anyhow::anyhow!("Aperiodic API key not configured; set api_key or {API_KEY_ENV}")
            })?,
    };

    let value = api_key.expose_secret();
    anyhow::ensure!(
        !value.is_empty() && value.bytes().all(|byte| (33..=126).contains(&byte)),
        "Aperiodic API key must contain visible ASCII characters",
    );

    Ok(api_key)
}

pub(crate) fn is_loopback(url: &Url) -> bool {
    match url.host() {
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;
    use serde_json::json;

    use super::*;

    #[rstest]
    fn test_config_defaults() {
        let config: AperiodicDataClientConfig = serde_json::from_value(json!({})).unwrap();

        assert_eq!(config, AperiodicDataClientConfig::builder().build());
        assert_eq!(config.api_key, None);
        assert_eq!(config.base_url_http, "https://aperiodic.io/api/v1");
        assert_eq!(config.base_url_ws, "wss://stream.aperiodic.io/v1/stream");
        assert_eq!(config.base_url_http_binance, None);
        assert!(config.publish_instrument);
    }

    #[rstest]
    fn test_config_overrides() {
        let config: AperiodicDataClientConfig = serde_json::from_value(json!({
            "api_key": "test-key",
            "base_url_http": "http://127.0.0.1:1234/api/v1",
            "base_url_ws": "ws://127.0.0.1:5678/v1/stream",
            "base_url_http_binance": "http://127.0.0.1:9101",
            "publish_instrument": false
        }))
        .unwrap();

        assert_eq!(
            config,
            AperiodicDataClientConfig::builder()
                .api_key(SecretString::from("test-key"))
                .base_url_http("http://127.0.0.1:1234/api/v1".into())
                .base_url_ws("ws://127.0.0.1:5678/v1/stream".into())
                .base_url_http_binance("http://127.0.0.1:9101".into())
                .publish_instrument(false)
                .build(),
        );
        assert!(!format!("{config:?}").contains("test-key"));
    }

    #[rstest]
    #[case::unknown_field(json!({"timeout": 1}), "unknown field `timeout`")]
    #[case::numeric_key(json!({"api_key": 1}), "expected a string")]
    #[case::numeric_url(json!({"base_url_ws": 1}), "expected a string")]
    #[case::string_flag(json!({"publish_instrument": "false"}), "expected a boolean")]
    fn test_config_rejects_invalid_fields(#[case] value: serde_json::Value, #[case] reason: &str) {
        let err = serde_json::from_value::<AperiodicDataClientConfig>(value).unwrap_err();

        assert!(err.to_string().contains(reason), "{err}");
    }

    #[rstest]
    #[case("")]
    #[case("has space")]
    #[case("line\nbreak")]
    #[case("non-ascii-\u{00e9}")]
    fn test_resolve_api_key_rejects_invalid_key(#[case] key: &str) {
        let err = resolve_api_key(Some(SecretString::from(key))).unwrap_err();

        assert_eq!(
            err.to_string(),
            "Aperiodic API key must contain visible ASCII characters"
        );
    }
}
