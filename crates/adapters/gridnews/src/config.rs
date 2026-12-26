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

//! Configuration for the
//! [GridNews](https://www.gridnews.io/docs/introduction?ref=nautilus) data client.

use std::fmt::Debug;

use nautilus_core::string::secret::SecretString;
use serde::{Deserialize, Serialize};
use url::{Host, Url};

const API_KEY_ENV: &str = "GRIDNEWS_API_KEY";
const HTTP_URL: &str = "https://api.gridnews.io";
const WS_URL: &str = "wss://stream.gridnews.io";

/// Settings for a [`GridNewsDataClient`](crate::data::GridNewsDataClient).
///
/// Clients read `GRIDNEWS_API_KEY` at construction when the config omits the API key.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[serde(default, deny_unknown_fields)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.adapters.gridnews", frozen, from_py_object)
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.adapters.gridnews")
)]
pub struct GridNewsDataClientConfig {
    /// API key. Defaults to `GRIDNEWS_API_KEY`.
    pub api_key: Option<SecretString>,
    /// HTTPS or numeric loopback HTTP origin. Defaults to the production Query API.
    pub base_url_http: Option<String>,
    /// WSS or numeric loopback WS origin. Defaults to the production Stream API.
    pub base_url_ws: Option<String>,
    /// Historical search requests per second, in [1, 1000000000]. Defaults to no client-side limit.
    pub max_requests_per_second: Option<u32>,
}

impl GridNewsDataClientConfig {
    /// Returns the Query API origin, with an explicit override taking precedence.
    #[must_use]
    pub fn http_url(&self) -> &str {
        self.base_url_http.as_deref().unwrap_or(HTTP_URL)
    }

    /// Returns the Stream API origin, with an explicit override taking precedence.
    #[must_use]
    pub fn ws_url(&self) -> &str {
        self.base_url_ws.as_deref().unwrap_or(WS_URL)
    }
}

impl Debug for GridNewsDataClientConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(GridNewsDataClientConfig))
            .field("api_key", &self.api_key)
            .finish_non_exhaustive()
    }
}

pub(crate) fn resolve_api_key(api_key: Option<SecretString>) -> anyhow::Result<SecretString> {
    let api_key = match api_key {
        Some(api_key) => api_key,
        None => std::env::var(API_KEY_ENV)
            .map(SecretString::from)
            .map_err(|_| anyhow::anyhow!("Set api_key or {API_KEY_ENV}"))?,
    };

    let key = api_key.expose_secret();
    anyhow::ensure!(
        !key.is_empty() && key.bytes().all(|b| (33..=126).contains(&b)),
        "GridNews API key must contain visible ASCII",
    );
    Ok(api_key)
}

pub(crate) fn parse_origin(value: &str, secure: &str, loopback: &str) -> Option<Url> {
    let url = Url::parse(value).ok()?;
    let is_loopback = match url.host() {
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        _ => false,
    };

    (((url.scheme() == secure && url.host_str().is_some())
        || (url.scheme() == loopback && is_loopback))
        && url.username().is_empty()
        && url.password().is_none()
        && url.path() == "/"
        && url.query().is_none()
        && url.fragment().is_none())
    .then_some(url)
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use rstest::rstest;
    use serde_json::json;

    use super::*;

    #[rstest]
    fn test_config_defaults() {
        let config: GridNewsDataClientConfig = serde_json::from_value(json!({})).unwrap();

        assert_eq!(config, GridNewsDataClientConfig::builder().build());
        assert_eq!(config.api_key, None);
        assert_eq!(config.base_url_http, None);
        assert_eq!(config.base_url_ws, None);
        assert_eq!(config.max_requests_per_second, None);
        assert_eq!(config.http_url(), "https://api.gridnews.io");
        assert_eq!(config.ws_url(), "wss://stream.gridnews.io");
    }

    #[rstest]
    fn test_config_overrides() {
        let config: GridNewsDataClientConfig = serde_json::from_value(json!({
            "api_key": "test-key",
            "base_url_http": "http://127.0.0.1:1234",
            "base_url_ws": "ws://127.0.0.1:5678",
            "max_requests_per_second": 25,
        }))
        .unwrap();

        assert_eq!(
            config,
            GridNewsDataClientConfig::builder()
                .api_key(SecretString::from("test-key"))
                .base_url_http("http://127.0.0.1:1234".into())
                .base_url_ws("ws://127.0.0.1:5678".into())
                .max_requests_per_second(25)
                .build(),
        );
        assert_eq!(config.http_url(), "http://127.0.0.1:1234");
        assert_eq!(config.ws_url(), "ws://127.0.0.1:5678");
    }

    #[rstest]
    fn test_config_debug_omits_secrets() {
        let config = GridNewsDataClientConfig::builder()
            .api_key(SecretString::from("test-key"))
            .base_url_http("https://test-user:test-password@api.gridnews.io".into())
            .base_url_ws("wss://stream.gridnews.io/?token=test-token".into())
            .build();

        assert_eq!(
            format!("{config:?}"),
            "GridNewsDataClientConfig { api_key: Some(<redacted>), .. }",
        );
    }

    #[rstest]
    #[case::unknown_field(json!({"timeout": 1}), "unknown field `timeout`")]
    #[case::previous_http_name(json!({"base_url": "https://api.gridnews.io"}), "unknown field `base_url`")]
    #[case::previous_ws_name(json!({"stream_url": "wss://stream.gridnews.io"}), "unknown field `stream_url`")]
    #[case::numeric_key(json!({"api_key": 1}), "expected a string")]
    #[case::numeric_url(json!({"base_url_ws": 1}), "expected a string")]
    #[case::negative_rate(json!({"max_requests_per_second": -1}), "invalid value")]
    fn test_config_rejects_invalid_fields(#[case] value: serde_json::Value, #[case] reason: &str) {
        let err = serde_json::from_value::<GridNewsDataClientConfig>(value).unwrap_err();

        assert!(err.to_string().contains(reason), "{err}");
    }

    #[rstest]
    fn test_resolve_api_key_requires_key() {
        if std::env::var_os(API_KEY_ENV).is_some() {
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "config::tests::test_resolve_api_key_requires_key",
                    "--exact",
                ])
                .env_remove(API_KEY_ENV)
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);

            assert!(output.status.success(), "{stdout}");
            assert!(stdout.contains("1 passed"), "{stdout}");
            return;
        }

        let err = resolve_api_key(None).unwrap_err();

        assert_eq!(err.to_string(), "Set api_key or GRIDNEWS_API_KEY");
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
            "GridNews API key must contain visible ASCII"
        );
    }

    #[rstest]
    #[case::https(
        "https://api.gridnews.io",
        "https",
        "http",
        Some("https://api.gridnews.io/")
    )]
    #[case::https_port(
        "https://api.gridnews.io:8443/",
        "https",
        "http",
        Some("https://api.gridnews.io:8443/")
    )]
    #[case::loopback_http(
        "http://127.0.0.1:8080",
        "https",
        "http",
        Some("http://127.0.0.1:8080/")
    )]
    #[case::loopback_http_ipv6("http://[::1]:8080", "https", "http", Some("http://[::1]:8080/"))]
    #[case::wss(
        "wss://stream.gridnews.io",
        "wss",
        "ws",
        Some("wss://stream.gridnews.io/")
    )]
    #[case::loopback_ws("ws://127.0.0.1:8080", "wss", "ws", Some("ws://127.0.0.1:8080/"))]
    #[case::remote_http("http://192.0.2.1", "https", "http", None)]
    #[case::named_loopback_http("http://localhost:8080", "https", "http", None)]
    #[case::remote_ws("ws://192.0.2.1", "wss", "ws", None)]
    #[case::other_scheme("wss://stream.gridnews.io", "https", "http", None)]
    #[case::username("https://test-user@api.gridnews.io", "https", "http", None)]
    #[case::password("wss://test-user:test-password@stream.gridnews.io", "wss", "ws", None)]
    #[case::path("https://api.gridnews.io/api", "https", "http", None)]
    #[case::query("wss://stream.gridnews.io/?token=test-token", "wss", "ws", None)]
    #[case::fragment("https://api.gridnews.io/#test-fragment", "https", "http", None)]
    #[case::unparsable("not a url", "https", "http", None)]
    fn test_parse_origin(
        #[case] value: &str,
        #[case] secure: &str,
        #[case] loopback: &str,
        #[case] expected: Option<&str>,
    ) {
        let origin = parse_origin(value, secure, loopback);

        assert_eq!(origin.as_ref().map(Url::as_str), expected);
    }
}
