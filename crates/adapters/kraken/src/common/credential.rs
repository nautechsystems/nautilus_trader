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

//! Request signing and authentication credentials for the Kraken API.

use std::{
    collections::HashMap,
    fmt::Debug,
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

use aws_lc_rs::{digest, hmac};
use base64::{Engine, engine::general_purpose::STANDARD};
use nautilus_core::{env::resolve_env_var_pair, string::secret::REDACTED};
use serde_urlencoded;
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

use crate::common::enums::{KrakenEnvironment, KrakenProductType};

/// Global atomic counter for nonce uniqueness within the same microsecond.
static NONCE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Returns the environment variable names for API credentials,
/// based on the product type and environment.
#[must_use]
pub fn credential_env_vars(
    product_type: KrakenProductType,
    environment: KrakenEnvironment,
) -> (&'static str, &'static str) {
    match product_type {
        KrakenProductType::Spot => ("KRAKEN_SPOT_API_KEY", "KRAKEN_SPOT_API_SECRET"),
        KrakenProductType::Futures => {
            if matches!(environment, KrakenEnvironment::Demo) {
                (
                    "KRAKEN_FUTURES_DEMO_API_KEY",
                    "KRAKEN_FUTURES_DEMO_API_SECRET",
                )
            } else {
                ("KRAKEN_FUTURES_API_KEY", "KRAKEN_FUTURES_API_SECRET")
            }
        }
    }
}

/// API credentials for Kraken authentication.
#[derive(Clone, Zeroize, ZeroizeOnDrop)]
pub struct KrakenCredential {
    api_key: String,
    api_secret: String,
}

impl Debug for KrakenCredential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(KrakenCredential))
            .field("api_key", &REDACTED)
            .field("api_secret", &REDACTED)
            .finish()
    }
}

impl KrakenCredential {
    /// Creates a new credential with the given API key and secret.
    pub fn new(api_key: impl Into<String>, api_secret: impl Into<String>) -> Self {
        Self {
            api_key: api_key.into(),
            api_secret: api_secret.into(),
        }
    }

    /// Load credentials from environment variables for Kraken Spot.
    ///
    /// Looks for `KRAKEN_SPOT_API_KEY` and `KRAKEN_SPOT_API_SECRET`.
    ///
    /// Note: Kraken Spot does not have a testnet environment.
    ///
    /// Returns `None` if either key or secret is not set.
    #[must_use]
    pub fn from_env_spot() -> Option<Self> {
        let (key_var, secret_var) =
            credential_env_vars(KrakenProductType::Spot, KrakenEnvironment::Live);
        let (k, s) = resolve_env_var_pair(None, None, key_var, secret_var)?;
        Some(Self::new(k, s))
    }

    /// Load credentials from environment variables for Kraken Futures.
    ///
    /// Looks for `KRAKEN_FUTURES_API_KEY` and `KRAKEN_FUTURES_API_SECRET` (live)
    /// or `KRAKEN_FUTURES_DEMO_API_KEY` and `KRAKEN_FUTURES_DEMO_API_SECRET` (demo).
    ///
    /// Returns `None` if either key or secret is not set.
    #[must_use]
    pub fn from_env_futures(demo: bool) -> Option<Self> {
        let environment = if demo {
            KrakenEnvironment::Demo
        } else {
            KrakenEnvironment::Live
        };

        let (key_var, secret_var) = credential_env_vars(KrakenProductType::Futures, environment);
        let (k, s) = resolve_env_var_pair(None, None, key_var, secret_var)?;
        Some(Self::new(k, s))
    }

    /// Resolves credentials from provided values or environment for Spot.
    ///
    /// If both `api_key` and `api_secret` are provided, uses those.
    /// Otherwise falls back to loading from environment variables.
    #[must_use]
    pub fn resolve_spot(api_key: Option<String>, api_secret: Option<String>) -> Option<Self> {
        let (key_var, secret_var) =
            credential_env_vars(KrakenProductType::Spot, KrakenEnvironment::Live);
        let (k, s) = resolve_env_var_pair(api_key, api_secret, key_var, secret_var)?;
        Some(Self::new(k, s))
    }

    /// Resolves credentials from provided values or environment for Futures.
    ///
    /// If both `api_key` and `api_secret` are provided, uses those.
    /// Otherwise falls back to loading from environment variables.
    #[must_use]
    pub fn resolve_futures(
        api_key: Option<String>,
        api_secret: Option<String>,
        demo: bool,
    ) -> Option<Self> {
        let environment = if demo {
            KrakenEnvironment::Demo
        } else {
            KrakenEnvironment::Live
        };

        let (key_var, secret_var) = credential_env_vars(KrakenProductType::Futures, environment);
        let (k, s) = resolve_env_var_pair(api_key, api_secret, key_var, secret_var)?;
        Some(Self::new(k, s))
    }

    /// Returns the API key.
    pub fn api_key(&self) -> &str {
        &self.api_key
    }

    /// Returns the API key and secret as cloned strings.
    pub fn into_parts(&self) -> (String, String) {
        (self.api_key.clone(), self.api_secret.clone())
    }

    /// Sign a request for Kraken Spot REST API.
    ///
    /// Kraken Spot uses HMAC-SHA512 with the following message:
    /// - path + SHA256(nonce + POST data)
    /// - The secret is base64 decoded before signing
    ///
    /// Note: "nonce + POST data" means the nonce value string is prepended
    /// to the URL-encoded POST body, e.g., "1234567890nonce=1234567890&param=value".
    pub fn sign_spot(
        &self,
        path: &str,
        nonce: u64,
        params: &HashMap<String, String>,
    ) -> anyhow::Result<(String, String)> {
        let secret = self.decode_secret()?;

        let nonce_str = nonce.to_string();
        let mut post_data = format!("nonce={nonce_str}");

        if !params.is_empty() {
            let encoded = serde_urlencoded::to_string(params)
                .map_err(|e| anyhow::anyhow!("Failed to encode params: {e}"))?;
            post_data.push('&');
            post_data.push_str(&encoded);
        }

        let sha_input = format!("{nonce_str}{post_data}");
        let hash = digest::digest(&digest::SHA256, sha_input.as_bytes());
        let mut message = path.as_bytes().to_vec();
        message.extend_from_slice(hash.as_ref());
        let key = hmac::Key::new(hmac::HMAC_SHA512, &secret);
        let signature = hmac::sign(&key, &message);

        Ok((STANDARD.encode(signature.as_ref()), post_data))
    }

    /// Sign a JSON request for Kraken Spot API (used for `CancelOrderBatch`, `AddOrderBatch`).
    ///
    /// These endpoints use JSON body instead of form-encoded.
    /// Signature: HMAC-SHA512(path + SHA256(nonce + `json_body`))
    pub fn sign_spot_json(
        &self,
        path: &str,
        nonce: u64,
        json_body: &str,
    ) -> anyhow::Result<String> {
        let secret = self.decode_secret()?;

        let nonce_str = nonce.to_string();
        let sha_input = format!("{nonce_str}{json_body}");
        let hash = digest::digest(&digest::SHA256, sha_input.as_bytes());
        let mut message = path.as_bytes().to_vec();
        message.extend_from_slice(hash.as_ref());
        let key = hmac::Key::new(hmac::HMAC_SHA512, &secret);
        let signature = hmac::sign(&key, &message);

        Ok(STANDARD.encode(signature.as_ref()))
    }

    /// Sign a request for Kraken Futures API v3.
    ///
    /// Kraken Futures authentication steps:
    /// 1. Strip "/derivatives" prefix from endpoint path
    /// 2. Concatenate: `postData + nonce + endpointPath`
    /// 3. SHA-256 hash the concatenation
    /// 4. Base64 decode the API secret
    /// 5. HMAC-SHA-512 of the SHA-256 hash using decoded secret
    /// 6. Base64 encode the result
    ///
    /// # References
    /// - <https://docs.kraken.com/api/docs/guides/futures-rest/>
    pub fn sign_futures(&self, path: &str, post_data: &str, nonce: u64) -> anyhow::Result<String> {
        let secret = self.decode_secret()?;

        let signing_path = path.strip_prefix("/derivatives").unwrap_or(path);
        let message = format!("{post_data}{nonce}{signing_path}");
        let hash = digest::digest(&digest::SHA256, message.as_bytes());
        let key = hmac::Key::new(hmac::HMAC_SHA512, &secret);
        let signature = hmac::sign(&key, hash.as_ref());

        Ok(STANDARD.encode(signature.as_ref()))
    }

    /// Sign a WebSocket challenge for Kraken Futures private feeds.
    ///
    /// The signing process is similar to REST API authentication:
    /// 1. SHA-256 hash the challenge string
    /// 2. HMAC-SHA-512 of the hash using decoded API secret
    /// 3. Base64 encode the result
    pub fn sign_ws_challenge(&self, challenge: &str) -> anyhow::Result<String> {
        let secret = self.decode_secret()?;

        let hash = digest::digest(&digest::SHA256, challenge.as_bytes());
        let key = hmac::Key::new(hmac::HMAC_SHA512, &secret);
        let signature = hmac::sign(&key, hash.as_ref());

        Ok(STANDARD.encode(signature.as_ref()))
    }

    fn decode_secret(&self) -> anyhow::Result<Zeroizing<Vec<u8>>> {
        let mut secret = Zeroizing::new(Vec::new());
        STANDARD
            .decode_vec(&self.api_secret, &mut secret)
            .map_err(|e| anyhow::anyhow!("Failed to decode API secret: {e}"))?;
        Ok(secret)
    }

    /// Returns a masked version of the API key for logging purposes.
    ///
    /// Shows first 4 and last 4 characters with ellipsis in between.
    /// For keys shorter than 8 characters, shows asterisks only.
    #[must_use]
    pub fn api_key_masked(&self) -> String {
        nautilus_core::string::secret::mask_api_key(&self.api_key)
    }
}

/// Generates a unique nonce for Kraken API requests.
///
/// Combines microseconds since epoch with an atomic counter to guarantee uniqueness
/// even when multiple requests are made within the same microsecond.
#[must_use]
pub fn generate_nonce() -> u64 {
    let micros = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("System time before UNIX epoch")
        .as_micros() as u64;

    let counter = NONCE_COUNTER.fetch_add(1, Ordering::Relaxed);
    micros.wrapping_add(counter)
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    #[rstest]
    fn test_credential_creation() {
        let cred = KrakenCredential::new("test_key", "test_secret");
        assert_eq!(cred.api_key(), "test_key");
    }

    #[rstest]
    fn test_generate_nonce_uniqueness() {
        let nonces: Vec<u64> = (0..1000).map(|_| generate_nonce()).collect();
        let unique: std::collections::HashSet<u64> = nonces.iter().copied().collect();
        assert_eq!(
            nonces.len(),
            unique.len(),
            "Generated nonces should be unique"
        );
    }

    #[rstest]
    fn test_signing_with_decoded_secret() {
        let secret = STANDARD.encode(b"test_secret_key_24bytes!");
        let cred = KrakenCredential::new("test_key", secret);
        let (spot, post_data) = cred
            .sign_spot("/0/private/AddOrder", 7, &HashMap::new())
            .unwrap();
        let spot_json = cred
            .sign_spot_json("/0/private/AddOrderBatch", 7, r#"{"orders":[]}"#)
            .unwrap();
        let futures = cred
            .sign_futures("/derivatives/api/v3/sendorder", "symbol=PI_XBTUSD", 7)
            .unwrap();
        let ws = cred.sign_ws_challenge("challenge").unwrap();

        assert_eq!(post_data, "nonce=7");
        assert_eq!(
            [spot, spot_json, futures, ws],
            [
                "eHANu/b337mln4HzdyYFzGnF0RkBNpTLSbkUTtEJgGa8DAf+dS4sXIbO0kNJU6X3YlukuVNTpxCvBzTgfIfqsw==",
                "weLm9Y9lIkdlB5irRnVdpsG/EPDRX0+wta6itQnyzSmgzqEMSX79cgFKIi9OlKX58Sb6C/N4q6WcB4sThjd28g==",
                "vCv3iSPgjyLHefJdDyrh3K9jrHpxImby7VpmiFWMUCURBJP67xTudn8aROrf99oR5s3Ij/A99eLyfnCD6rBuNg==",
                "zFOlCI9i263NiPYij+3al1sXslbhk2+rUJy7Txqoo+ur8NDfskLmOXpPT7+aSA85+L+iYgQRIsP9bFlPruT6gA==",
            ]
        );
    }

    #[rstest]
    fn test_sign_futures_uses_url_encoded_post_data() {
        // This test documents that sign_futures expects URL-encoded post data,
        // which must match the body actually sent in the HTTP request.
        // Using a valid base64-encoded secret (24 bytes -> 32 base64 chars)
        let secret = STANDARD.encode(b"test_secret_key_24bytes!");
        let cred = KrakenCredential::new("test_key", secret);

        let endpoint = "/derivatives/api/v3/sendorder";
        let nonce = 1_234_567_890_u64;

        // Create params and URL-encode them (same format as HTTP client)
        let mut params = HashMap::new();
        params.insert("symbol".to_string(), "PI_XBTUSD".to_string());
        params.insert("side".to_string(), "buy".to_string());
        params.insert("orderType".to_string(), "lmt".to_string());
        params.insert("size".to_string(), "100".to_string());
        params.insert("limitPrice".to_string(), "50000.5".to_string());

        let post_data = serde_urlencoded::to_string(&params).unwrap();

        // Signature is: SHA256(postData + nonce + path) -> HMAC-SHA512 -> base64
        let signature = cred.sign_futures(endpoint, &post_data, nonce).unwrap();

        // Signature should be non-empty base64
        assert!(!signature.is_empty());
        assert!(STANDARD.decode(&signature).is_ok());

        // Same params and nonce should produce same signature (deterministic)
        let signature2 = cred.sign_futures(endpoint, &post_data, nonce).unwrap();
        assert_eq!(signature, signature2);

        // Different post_data should produce different signature
        let different_post_data = "symbol=PI_ETHUSD&side=sell";
        let different_sig = cred
            .sign_futures(endpoint, different_post_data, nonce)
            .unwrap();
        assert_ne!(signature, different_sig);

        // Different nonce should produce different signature
        let different_nonce_sig = cred.sign_futures(endpoint, &post_data, nonce + 1).unwrap();
        assert_ne!(signature, different_nonce_sig);
    }

    #[rstest]
    fn test_sign_futures_strips_derivatives_prefix() {
        // Verify that /derivatives prefix is stripped before signing
        let secret = STANDARD.encode(b"test_secret_key_24bytes!");
        let cred = KrakenCredential::new("test_key", secret);
        let nonce = 1_234_567_890_u64;

        // Signing with /derivatives prefix should produce same result as without
        let with_prefix = cred
            .sign_futures("/derivatives/api/v3/openpositions", "", nonce)
            .unwrap();
        let without_prefix = cred
            .sign_futures("/api/v3/openpositions", "", nonce)
            .unwrap();

        assert_eq!(with_prefix, without_prefix);
    }

    #[rstest]
    fn test_resolve_spot_with_both_args() {
        let result =
            KrakenCredential::resolve_spot(Some("key".to_string()), Some("secret".to_string()));
        assert!(result.is_some());
        let cred = result.unwrap();
        assert_eq!(cred.api_key(), "key");
    }

    #[rstest]
    fn test_resolve_spot_with_partial_args() {
        let (_, secret_var) = credential_env_vars(KrakenProductType::Spot, KrakenEnvironment::Live);

        // Each field resolves independently: provided key + env secret
        if std::env::var(secret_var).is_ok() {
            let result = KrakenCredential::resolve_spot(Some("key".to_string()), None);
            assert!(result.is_some());
            assert_eq!(result.unwrap().api_key(), "key");
        } else {
            let result = KrakenCredential::resolve_spot(Some("key".to_string()), None);
            assert!(result.is_none());
        }
    }

    #[rstest]
    fn test_resolve_futures_with_both_args() {
        let result = KrakenCredential::resolve_futures(
            Some("key".to_string()),
            Some("secret".to_string()),
            false,
        );
        assert!(result.is_some());
        let cred = result.unwrap();
        assert_eq!(cred.api_key(), "key");
    }

    #[rstest]
    fn test_resolve_futures_with_partial_args() {
        let (_, secret_var) =
            credential_env_vars(KrakenProductType::Futures, KrakenEnvironment::Live);

        // Each field resolves independently: provided key + env secret
        if std::env::var(secret_var).is_ok() {
            let result = KrakenCredential::resolve_futures(Some("key".to_string()), None, false);
            assert!(result.is_some());
            assert_eq!(result.unwrap().api_key(), "key");
        } else {
            let result = KrakenCredential::resolve_futures(Some("key".to_string()), None, false);
            assert!(result.is_none());
        }
    }

    #[rstest]
    fn test_debug_redacts_secret() {
        let cred = KrakenCredential::new("test_key", "test_secret");
        let dbg_out = format!("{cred:?}");

        assert_eq!(dbg_out.matches(REDACTED).count(), 2);
        assert!(!dbg_out.contains("test_key"));
        assert!(!dbg_out.contains("test_secret"));
    }
}
