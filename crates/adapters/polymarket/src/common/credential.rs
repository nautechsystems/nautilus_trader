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

//! Credential management for the Polymarket adapter.

use std::{
    fmt::{Debug, Display},
    str::FromStr,
};

use alloy::signers::local::PrivateKeySigner;
use alloy_primitives::Address;
use aws_lc_rs::hmac;
use base64::{Engine, engine::general_purpose::URL_SAFE};
use nautilus_core::{
    env::{get_or_env_var, get_or_env_var_opt},
    hex,
    string::secret::{REDACTED, SecretString, mask_api_key},
};
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

use crate::http::error::{Error, Result};

const API_KEY_VAR: &str = "POLYMARKET_API_KEY";
const API_SECRET_VAR: &str = "POLYMARKET_API_SECRET";
const PASSPHRASE_VAR: &str = "POLYMARKET_PASSPHRASE";
const PRIVATE_KEY_VAR: &str = "POLYMARKET_PK";
const FUNDER_VAR: &str = "POLYMARKET_FUNDER";
const RELAYER_API_KEY_VAR: &str = "POLYMARKET_RELAYER_API_KEY";
const RELAYER_SIGNER_ADDRESS_VAR: &str = "POLYMARKET_RELAYER_SIGNER_ADDRESS";

/// Returns `(api_key_var, api_secret_var, passphrase_var, private_key_var, funder_var)`.
#[must_use]
pub const fn credential_env_vars() -> (
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    &'static str,
) {
    (
        API_KEY_VAR,
        API_SECRET_VAR,
        PASSPHRASE_VAR,
        PRIVATE_KEY_VAR,
        FUNDER_VAR,
    )
}

/// Returns `(relayer_api_key_var, relayer_signer_address_var)`.
#[must_use]
pub const fn relayer_credential_env_vars() -> (&'static str, &'static str) {
    (RELAYER_API_KEY_VAR, RELAYER_SIGNER_ADDRESS_VAR)
}

/// Secure wrapper for an EVM private key, zeroized on drop.
#[derive(Clone, Zeroize, ZeroizeOnDrop)]
pub struct EvmPrivateKey {
    formatted_key: String,
    raw_bytes: Vec<u8>,
}

impl EvmPrivateKey {
    /// Creates a new [`EvmPrivateKey`] from a hex string (with or without `0x` prefix).
    pub fn new(key: &str) -> Result<Self> {
        let key = Zeroizing::new(key.trim().to_string());
        let hex_key = key.strip_prefix("0x").unwrap_or(&key);
        if hex_key.len() != 64 {
            return Err(Error::bad_request(
                "EVM private key must be 32 bytes (64 hex chars)",
            ));
        }

        if !hex_key.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(Error::bad_request("EVM private key must be valid hex"));
        }

        let normalized = Zeroizing::new(hex_key.to_lowercase());
        let formatted = format!("0x{}", normalized.as_str());

        let raw_bytes = hex::decode(&normalized)
            .map_err(|_| Error::bad_request("Invalid hex in private key"))?;

        if raw_bytes.len() != 32 {
            return Err(Error::bad_request(
                "EVM private key must be exactly 32 bytes",
            ));
        }

        Ok(Self {
            formatted_key: formatted,
            raw_bytes,
        })
    }

    pub fn as_hex(&self) -> &str {
        &self.formatted_key
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.raw_bytes
    }
}

impl Debug for EvmPrivateKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "EvmPrivateKey({REDACTED})")
    }
}

impl Display for EvmPrivateKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "EvmPrivateKey({REDACTED})")
    }
}

/// L2 API credential with HMAC-SHA256 signing for authenticated requests.
///
/// Zeroizes the API key, decoded secret, and passphrase on drop.
/// Decodes the base64 secret and initializes the HMAC key once at construction.
/// `aws-lc-rs` cleanses the native HMAC context when the key is dropped.
#[derive(Clone)]
pub struct Credential {
    api_key: SecretString,
    secret_bytes: Vec<u8>,
    signing_key: hmac::Key,
    passphrase: String,
}

impl Credential {
    /// Creates a new credential. The `api_secret` must be base64-encoded.
    #[expect(
        clippy::needless_pass_by_value,
        reason = "ownership ensures the encoded secret is zeroized immediately after decoding"
    )]
    pub fn new(
        api_key: SecretString,
        api_secret: SecretString,
        passphrase: SecretString,
    ) -> Result<Self> {
        // Polymarket API secrets are URL-safe base64 encoded
        let secret_bytes = URL_SAFE
            .decode(api_secret.expose_secret())
            .map_err(|e| Error::auth(format!("Invalid base64 API secret: {e}")))?;
        let signing_key = hmac::Key::new(hmac::HMAC_SHA256, &secret_bytes);

        Ok(Self {
            api_key,
            secret_bytes,
            signing_key,
            passphrase: passphrase.into_inner(),
        })
    }

    pub(crate) fn api_key_str(&self) -> &str {
        self.api_key.expose_secret()
    }

    pub fn passphrase(&self) -> &str {
        &self.passphrase
    }

    /// Returns the raw API secret as a base64-encoded string.
    ///
    /// Used for WebSocket user channel authentication which expects the raw
    /// secret (not an HMAC signature).
    pub fn api_secret(&self) -> SecretString {
        URL_SAFE.encode(&self.secret_bytes).into()
    }

    /// Signs a request with HMAC-SHA256 and returns the base64-encoded signature.
    ///
    /// Message format: `{timestamp}{method}{request_path}{body}`
    pub fn sign(&self, timestamp: &str, method: &str, request_path: &str, body: &str) -> String {
        let mut context = hmac::Context::with_key(&self.signing_key);
        context.update(timestamp.as_bytes());
        context.update(method.as_bytes());
        context.update(request_path.as_bytes());
        context.update(body.as_bytes());
        let tag = context.sign();
        URL_SAFE.encode(tag.as_ref())
    }

    /// Resolves from provided values, falling back to environment variables.
    pub fn resolve(
        api_key: Option<SecretString>,
        api_secret: Option<SecretString>,
        passphrase: Option<SecretString>,
    ) -> Result<Self> {
        let key = resolve_secret(api_key, "api_key", API_KEY_VAR)?;
        let secret = resolve_secret(api_secret, "api_secret", API_SECRET_VAR)?;
        let pass = resolve_secret(passphrase, "passphrase", PASSPHRASE_VAR)?;

        Self::new(key, secret, pass)
    }

    pub fn from_env() -> Result<Self> {
        Self::resolve(None, None, None)
    }
}

/// Relayer API key used to authorize gasless Deposit Wallet submissions.
#[derive(Clone)]
pub struct RelayerApiKey {
    key: SecretString,
    address: String,
}

impl RelayerApiKey {
    /// Creates a Relayer API key from the key value and signer address.
    ///
    /// # Errors
    ///
    /// Returns an error if the key is empty or `address` is not a valid EVM address.
    pub fn new(key: SecretString, address: &str) -> Result<Self> {
        if key.expose_secret().trim().is_empty() {
            return Err(Error::bad_request("Relayer API key must not be empty"));
        }

        let parsed = Address::from_str(address.trim())
            .map_err(|e| Error::bad_request(format!("Invalid Relayer API key address: {e}")))?;
        Ok(Self {
            key,
            address: format!("{parsed:#x}"),
        })
    }

    #[must_use]
    pub fn key(&self) -> &str {
        self.key.expose_secret()
    }

    #[must_use]
    pub fn address(&self) -> &str {
        &self.address
    }

    /// Resolves from provided values, falling back to environment variables.
    ///
    /// # Errors
    ///
    /// Returns an error if either value is missing or invalid.
    pub fn resolve(key: Option<SecretString>, address: Option<String>) -> Result<Self> {
        let key = key.filter(|value| !value.expose_secret().trim().is_empty());
        let key = resolve_secret(key, "relayer_api_key", RELAYER_API_KEY_VAR)?;

        let address = match address.filter(|value| !value.trim().is_empty()) {
            Some(address) => address,
            None => get_or_env_var(None, RELAYER_SIGNER_ADDRESS_VAR).map_err(|_| {
                Error::bad_request(format!(
                    "{RELAYER_SIGNER_ADDRESS_VAR} environment variable is not set"
                ))
            })?,
        };

        Self::new(key, &address)
    }

    /// Resolves Relayer credentials from the environment.
    ///
    /// # Errors
    ///
    /// Returns an error if either environment variable is missing or invalid.
    pub fn from_env() -> Result<Self> {
        Self::resolve(None, None)
    }
}

impl Debug for RelayerApiKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(RelayerApiKey))
            .field("key", &REDACTED)
            .field("address", &self.address)
            .finish()
    }
}

impl Drop for Credential {
    fn drop(&mut self) {
        self.api_key.zeroize();
        self.secret_bytes.zeroize();
        self.passphrase.zeroize();
    }
}

impl Debug for Credential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(Credential))
            .field("api_key", &REDACTED)
            .field("secret_bytes", &REDACTED)
            .field("passphrase", &REDACTED)
            .finish()
    }
}

/// Complete secrets configuration for Polymarket.
///
/// Ethereum address derived from the private key (lowercased with `0x` prefix).
#[derive(Clone)]
pub struct Secrets {
    pub private_key: EvmPrivateKey,
    pub credential: Credential,
    pub funder: Option<String>,
    pub address: String,
}

impl Debug for Secrets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(Secrets))
            .field("private_key", &self.private_key)
            .field("credential", &self.credential)
            .field("address", &self.address)
            .field(
                "funder",
                &self.funder.as_deref().map(|s| {
                    if s.len() > 10 {
                        format!("{}...{}", &s[..6], &s[s.len() - 4..])
                    } else {
                        s.to_string()
                    }
                }),
            )
            .finish()
    }
}

impl Secrets {
    /// Resolves from provided values, falling back to environment variables.
    pub fn resolve(
        private_key: Option<SecretString>,
        api_key: Option<SecretString>,
        api_secret: Option<SecretString>,
        passphrase: Option<SecretString>,
        funder: Option<String>,
    ) -> Result<Self> {
        let pk_str = resolve_secret(private_key, "private_key", PRIVATE_KEY_VAR)?;

        let private_key = EvmPrivateKey::new(pk_str.expose_secret())?;
        let credential = Credential::resolve(api_key, api_secret, passphrase)?;

        validate_env_override(funder.as_deref(), "funder", FUNDER_VAR)?;

        let funder = get_or_env_var_opt(funder, FUNDER_VAR)
            .filter(|s| !s.trim().is_empty())
            .map(|value| {
                Address::from_str(value.trim())
                    .map(|address| format!("{address:#x}"))
                    .map_err(|e| Error::bad_request(format!("Invalid funder address: {e}")))
            })
            .transpose()?;

        let key_hex = private_key
            .as_hex()
            .strip_prefix("0x")
            .unwrap_or(private_key.as_hex());
        let signer = PrivateKeySigner::from_str(key_hex)
            .map_err(|e| Error::bad_request(format!("Failed to derive address: {e}")))?;
        let address = format!("{:#x}", signer.address());

        log::debug!(
            "Polymarket credentials resolved: address={}, funder={:?}, api_key={}",
            address,
            funder.as_deref().map(|s| &s[..10.min(s.len())]),
            mask_api_key(credential.api_key_str()),
        );

        Ok(Self {
            private_key,
            credential,
            funder,
            address,
        })
    }

    pub fn from_env() -> Result<Self> {
        Self::resolve(None, None, None, None, None)
    }
}

fn resolve_secret(value: Option<SecretString>, field: &str, env_var: &str) -> Result<SecretString> {
    validate_env_override(
        value.as_ref().map(SecretString::expose_secret),
        field,
        env_var,
    )?;

    if let Some(value) = value {
        return Ok(value);
    }

    get_or_env_var(None, env_var)
        .map(SecretString::from)
        .map_err(|_| Error::bad_request(format!("{env_var} environment variable is not set")))
}

pub(crate) fn validate_env_override(value: Option<&str>, field: &str, env_var: &str) -> Result<()> {
    if value.is_some_and(|value| value.trim().is_empty()) {
        return Err(Error::bad_request(format!(
            "{field} must not be blank; omit it or pass None to use {env_var}"
        )));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    const TEST_PRIVATE_KEY: &str =
        "0x1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef";

    fn test_secret_b64() -> String {
        URL_SAFE.encode(b"test_secret_key_32bytes_pad12345")
    }

    #[rstest]
    fn test_evm_private_key_with_0x_prefix() {
        let key = EvmPrivateKey::new(TEST_PRIVATE_KEY).unwrap();
        assert_eq!(key.as_hex(), TEST_PRIVATE_KEY);
        assert_eq!(key.as_bytes().len(), 32);
    }

    #[rstest]
    fn test_evm_private_key_without_0x_prefix() {
        let key = EvmPrivateKey::new(&TEST_PRIVATE_KEY[2..]).unwrap();
        assert_eq!(key.as_hex(), TEST_PRIVATE_KEY);
    }

    #[rstest]
    fn test_evm_private_key_invalid_length() {
        assert!(EvmPrivateKey::new("0x123").is_err());
    }

    #[rstest]
    fn test_evm_private_key_invalid_hex() {
        let bad = "0x123g567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef";
        assert!(EvmPrivateKey::new(bad).is_err());
    }

    #[rstest]
    fn test_evm_private_key_debug_redacts() {
        let key = EvmPrivateKey::new(TEST_PRIVATE_KEY).unwrap();
        let debug = format!("{key:?}");
        assert_eq!(debug, format!("EvmPrivateKey({REDACTED})"));
        assert!(!debug.contains("1234"));
    }

    #[rstest]
    fn test_credential_creation() {
        let cred = Credential::new(
            "test_api_key".into(),
            test_secret_b64().into(),
            "test_pass".into(),
        )
        .unwrap();
        let api_secret = cred.api_secret();

        assert_eq!(cred.api_key_str(), "test_api_key");
        assert_eq!(cred.passphrase(), "test_pass");
        assert_eq!(api_secret.expose_secret(), test_secret_b64());
        assert_eq!(format!("{api_secret:?}"), REDACTED);
    }

    #[rstest]
    fn test_credential_retains_secret_allocations() {
        let secret = test_secret_b64();
        let decoded = URL_SAFE.decode(&secret).unwrap();
        let mut api_key = String::with_capacity(256);
        api_key.push_str("test-api-key");
        let allocation = (api_key.as_ptr(), api_key.capacity());

        let mut credential =
            Credential::new(api_key.into(), secret.into(), "test_pass".into()).unwrap();
        let retained = std::mem::take(&mut credential.api_key).into_inner();

        assert_eq!(credential.secret_bytes, decoded);
        assert_eq!(credential.secret_bytes.capacity(), decoded.capacity());
        assert_ne!(decoded.capacity(), decoded.len());
        assert_eq!(retained, "test-api-key");
        assert_eq!((retained.as_ptr(), retained.capacity()), allocation);
    }

    #[rstest]
    fn test_credential_invalid_base64_secret() {
        let result = Credential::new("key".into(), "not-valid-base64!!!".into(), "pass".into());
        assert!(result.is_err());
    }

    #[rstest]
    fn test_credential_sign_produces_base64() {
        let cred = Credential::new(
            "key".into(),
            URL_SAFE.encode(b"test_secret").into(),
            "pass".into(),
        )
        .unwrap();

        let sig = cred.sign("1234567890", "GET", "/order", "");
        assert!(URL_SAFE.decode(&sig).is_ok());
    }

    #[rstest]
    fn test_credential_sign_deterministic() {
        let cred = Credential::new(
            "key".into(),
            URL_SAFE.encode(b"deterministic_test").into(),
            "pass".into(),
        )
        .unwrap();

        let sig1 = cred.sign("1000", "POST", "/order", r#"{"price":"0.5"}"#);
        let sig2 = cred.sign("1000", "POST", "/order", r#"{"price":"0.5"}"#);
        assert_eq!(sig1, sig2);
    }

    #[rstest]
    fn test_credential_sign_different_timestamps() {
        let cred = Credential::new(
            "key".into(),
            URL_SAFE.encode(b"test_key").into(),
            "pass".into(),
        )
        .unwrap();

        let sig1 = cred.sign("1000", "GET", "/order", "");
        let sig2 = cred.sign("1001", "GET", "/order", "");
        assert_ne!(sig1, sig2);
    }

    #[rstest]
    fn test_credential_sign_different_methods() {
        let cred = Credential::new(
            "key".into(),
            URL_SAFE.encode(b"test_key").into(),
            "pass".into(),
        )
        .unwrap();

        let sig1 = cred.sign("1000", "GET", "/order", "");
        let sig2 = cred.sign("1000", "POST", "/order", "");
        assert_ne!(sig1, sig2);
    }

    #[rstest]
    fn test_credential_sign_different_paths() {
        let cred = Credential::new(
            "key".into(),
            URL_SAFE.encode(b"test_key").into(),
            "pass".into(),
        )
        .unwrap();

        let sig1 = cred.sign("1000", "GET", "/order", "");
        let sig2 = cred.sign("1000", "GET", "/trades", "");
        assert_ne!(sig1, sig2);
    }

    #[rstest]
    fn test_credential_sign_different_bodies() {
        let cred = Credential::new(
            "key".into(),
            URL_SAFE.encode(b"test_key").into(),
            "pass".into(),
        )
        .unwrap();

        let sig1 = cred.sign("1000", "POST", "/order", r#"{"a":1}"#);
        let sig2 = cred.sign("1000", "POST", "/order", r#"{"a":2}"#);
        assert_ne!(sig1, sig2);
    }

    #[rstest]
    fn test_credential_sign_empty_body() {
        let cred = Credential::new(
            "key".into(),
            URL_SAFE.encode(b"test_key").into(),
            "pass".into(),
        )
        .unwrap();

        let sig1 = cred.sign("1000", "GET", "/order", "");
        let sig2 = cred.sign("1000", "GET", "/order", "{}");
        assert_ne!(sig1, sig2);
    }

    // Test vectors from Polymarket SDK (rs-clob-client/src/auth.rs)
    const SDK_SECRET: &str = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
    const SDK_PASSPHRASE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    #[rstest]
    fn test_credential_sign_matches_sdk_l2_vector() {
        let cred = Credential::new(
            "00000000-0000-0000-0000-000000000000".into(),
            SDK_SECRET.into(),
            SDK_PASSPHRASE.into(),
        )
        .unwrap();

        // SDK test: timestamp=1, GET, "/", empty body
        let sig = cred.sign("1", "GET", "/", "");
        assert_eq!(sig, "eHaylCwqRSOa2LFD77Nt_SaTpbsxzN8eTEI3LryhEj4=");
    }

    #[rstest]
    fn test_credential_sign_matches_sdk_hmac_vector() {
        let cred = Credential::new("key".into(), SDK_SECRET.into(), "pass".into()).unwrap();

        // SDK test: raw message "1000000test-sign/orders{"hash":"0x123"}"
        let sig = cred.sign("1000000", "test-sign", "/orders", r#"{"hash":"0x123"}"#);
        assert_eq!(sig, "4gJVbox-R6XlDK4nlaicig0_ANVL1qdcahiL8CXfXLM=");
    }

    #[rstest]
    fn test_credential_debug_redacts_secret() {
        let cred = Credential::new(
            "my_api_key_12345678".into(),
            test_secret_b64().into(),
            "my_passphrase".into(),
        )
        .unwrap();

        let debug = format!("{cred:?}");
        assert_eq!(debug.matches(REDACTED).count(), 3);
        assert!(!debug.contains("my_api_key_12345678"));
        assert!(!debug.contains("test_secret"));
        assert!(!debug.contains("my_passphrase"));
    }

    #[rstest]
    fn test_relayer_api_key_normalizes_address_and_redacts_key() {
        let key = RelayerApiKey::new(
            "relayer-secret".into(),
            "0xF39Fd6e51aad88F6F4ce6aB8827279cffFb92266",
        )
        .unwrap();
        assert_eq!(key.key(), "relayer-secret");
        assert_eq!(key.address(), "0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266");
        let debug = format!("{key:?}");
        assert!(debug.contains(REDACTED));
        assert!(!debug.contains("relayer-secret"));
    }

    #[rstest]
    fn test_relayer_api_key_retains_secret_owner_and_allocation() {
        let mut value = String::with_capacity(4096);
        value.push_str("relayer-secret");
        let allocation = value.as_ptr();
        let key =
            RelayerApiKey::new(value.into(), "0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266").unwrap();
        let secret: &SecretString = &key.key;

        assert_eq!(secret.expose_secret().as_ptr(), allocation);

        let cloned = key.clone();
        drop(key);

        assert_eq!(cloned.key(), "relayer-secret");
        assert_eq!(
            cloned.address(),
            "0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266"
        );
        assert_eq!(
            format!("{cloned:?}"),
            "RelayerApiKey { key: \"<redacted>\", address: \"0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266\" }",
        );
    }

    #[rstest]
    fn test_relayer_api_key_rejects_empty_key_and_invalid_address() {
        assert!(
            RelayerApiKey::new("".into(), "0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266").is_err()
        );
        assert!(RelayerApiKey::new("key".into(), "not-an-address").is_err());
    }

    #[rstest]
    #[case("")]
    #[case(" \t")]
    fn blank_override_never_falls_back(#[case] blank: &str) {
        let error = resolve_secret(Some(blank.into()), "private_key", "POLYMARKET_PK").unwrap_err();
        assert_eq!(
            error.to_string(),
            "bad request: private_key must not be blank; omit it or pass None to use POLYMARKET_PK"
        );
    }

    #[rstest]
    fn explicit_override_does_not_require_environment() {
        let resolved = resolve_secret(
            Some("explicit-value".into()),
            "api_key",
            "POLYMARKET_CONFIG_TEST_MISSING_VARIABLE",
        )
        .unwrap();
        assert_eq!(resolved.expose_secret(), "explicit-value");
    }

    #[rstest]
    fn omitted_override_requires_environment() {
        let error =
            resolve_secret(None, "api_key", "POLYMARKET_CONFIG_TEST_MISSING_VARIABLE").unwrap_err();
        assert_eq!(
            error.to_string(),
            "bad request: POLYMARKET_CONFIG_TEST_MISSING_VARIABLE environment variable is not set"
        );
    }
}
