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

//! Lighter credential storage and resolution.
//!
//! Resolve the API key and account from config or the selected deployment environment.

use std::fmt::Debug;

use anyhow::Context;
use nautilus_core::{env::get_or_env_var_opt, hex, string::secret::REDACTED};
use secp256k1::constants::SECRET_KEY_SIZE;
use zeroize::{ZeroizeOnDrop, Zeroizing};

use crate::{
    common::enums::{LighterDeployment, LighterEnvironment},
    signing::{curve::SCALAR_BYTES, ecdsa::EcdsaPrivateKey, schnorr::PrivateKey, tx::TxSigner},
};

#[cfg(all(feature = "simulation", madsim))]
pub(crate) const SIMULATION_KEY_BYTE: u8 = 1;

const LIGHTER_API_KEY_INDEX_VAR: &str = "LIGHTER_API_KEY_INDEX";
const LIGHTER_API_SECRET_VAR: &str = "LIGHTER_API_SECRET";
const LIGHTER_ACCOUNT_INDEX_VAR: &str = "LIGHTER_ACCOUNT_INDEX";
const LIGHTER_TESTNET_API_KEY_INDEX_VAR: &str = "LIGHTER_TESTNET_API_KEY_INDEX";
const LIGHTER_TESTNET_API_SECRET_VAR: &str = "LIGHTER_TESTNET_API_SECRET";
const LIGHTER_TESTNET_ACCOUNT_INDEX_VAR: &str = "LIGHTER_TESTNET_ACCOUNT_INDEX";
const LIGHTER_ROBINHOOD_API_KEY_INDEX_VAR: &str = "LIGHTER_ROBINHOOD_API_KEY_INDEX";
const LIGHTER_ROBINHOOD_API_SECRET_VAR: &str = "LIGHTER_ROBINHOOD_API_SECRET";
const LIGHTER_ROBINHOOD_ACCOUNT_INDEX_VAR: &str = "LIGHTER_ROBINHOOD_ACCOUNT_INDEX";
const LIGHTER_ROBINHOOD_TESTNET_API_KEY_INDEX_VAR: &str = "LIGHTER_ROBINHOOD_TESTNET_API_KEY_INDEX";
const LIGHTER_ROBINHOOD_TESTNET_API_SECRET_VAR: &str = "LIGHTER_ROBINHOOD_TESTNET_API_SECRET";
const LIGHTER_ROBINHOOD_TESTNET_ACCOUNT_INDEX_VAR: &str = "LIGHTER_ROBINHOOD_TESTNET_ACCOUNT_INDEX";

/// Environment variable names for Lighter credentials.
///
/// Returns `(api_key_index_var, api_secret_var, account_index_var)`. The
/// `api_key_index_var` holds the per-account API key slot (0..=254), the
/// `api_secret_var` holds the hex-encoded private key, and the
/// `account_index_var` holds the account number assigned at registration.
#[must_use]
pub const fn credential_env_vars(
    environment: LighterEnvironment,
) -> (&'static str, &'static str, &'static str) {
    credential_env_vars_for_deployment(LighterDeployment::Lighter, environment)
}

/// Environment variable names for credentials on a Lighter protocol deployment.
///
/// Returns `(api_key_index_var, api_secret_var, account_index_var)`. The
/// deployment and environment select an independent credential namespace.
#[must_use]
pub const fn credential_env_vars_for_deployment(
    deployment: LighterDeployment,
    environment: LighterEnvironment,
) -> (&'static str, &'static str, &'static str) {
    match (deployment, environment) {
        (LighterDeployment::Lighter, LighterEnvironment::Mainnet) => (
            LIGHTER_API_KEY_INDEX_VAR,
            LIGHTER_API_SECRET_VAR,
            LIGHTER_ACCOUNT_INDEX_VAR,
        ),
        (LighterDeployment::Lighter, LighterEnvironment::Testnet) => (
            LIGHTER_TESTNET_API_KEY_INDEX_VAR,
            LIGHTER_TESTNET_API_SECRET_VAR,
            LIGHTER_TESTNET_ACCOUNT_INDEX_VAR,
        ),
        (LighterDeployment::Robinhood, LighterEnvironment::Mainnet) => (
            LIGHTER_ROBINHOOD_API_KEY_INDEX_VAR,
            LIGHTER_ROBINHOOD_API_SECRET_VAR,
            LIGHTER_ROBINHOOD_ACCOUNT_INDEX_VAR,
        ),
        (LighterDeployment::Robinhood, LighterEnvironment::Testnet) => (
            LIGHTER_ROBINHOOD_TESTNET_API_KEY_INDEX_VAR,
            LIGHTER_ROBINHOOD_TESTNET_API_SECRET_VAR,
            LIGHTER_ROBINHOOD_TESTNET_ACCOUNT_INDEX_VAR,
        ),
    }
}

/// Lighter API credentials required for authenticated REST, private WebSocket,
/// and L2 transaction signing.
///
/// Lighter identifies API keys by numeric index. The API private key signs both
/// auth tokens and L2 transactions for `(account_index, api_key_index)`.
///
/// With `simulation` and `cfg(madsim)`, supply account 1234, key index 5, and a synthetic
/// key of 32 (ECDSA) or 40 (Schnorr) bytes, each set to `0x01`. Simulation ignores
/// credential environment variables and rejects other credentials.
#[derive(Clone, ZeroizeOnDrop)]
pub struct Credential {
    api_key_index: u8,
    account_index: i64,
    private_key: ApiKey,
}

impl Debug for Credential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(Credential))
            .field("api_key_index", &self.api_key_index)
            .field("account_index", &self.account_index)
            .field("api_secret", &REDACTED)
            .finish()
    }
}

impl Credential {
    /// Creates a new [`Credential`] instance from a key index, private key, and
    /// account index.
    ///
    /// ECDSA credentials use the Lighter Core address domain. Use [`Self::resolve_for_deployment`]
    /// for Robinhood Chain.
    ///
    /// # Errors
    ///
    /// Returns an error if the indexes are invalid or the secret fails to parse as
    /// a 32-byte ECDSA or 40-byte Schnorr hex private key.
    pub fn new(
        api_key_index: u8,
        api_secret: impl Into<String>,
        account_index: u64,
    ) -> anyhow::Result<Self> {
        Self::new_for_deployment(
            api_key_index,
            api_secret,
            account_index,
            LighterDeployment::Lighter,
        )
    }

    fn new_for_deployment(
        api_key_index: u8,
        api_secret: impl Into<String>,
        account_index: u64,
        deployment: LighterDeployment,
    ) -> anyhow::Result<Self> {
        let api_key_index = ensure_api_key_index(api_key_index)?;
        let account_index = i64::try_from(account_index)
            .context("Lighter account index exceeds signed 64-bit range")?;

        #[cfg(all(feature = "simulation", madsim))]
        anyhow::ensure!(
            (account_index, api_key_index) == (1234, 5),
            "Lighter simulation requires account 1234 and API key index 5"
        );

        let secret = Zeroizing::new(api_secret.into());
        let private_key = decode_private_key_hex(&secret, deployment)?;

        Ok(Self {
            api_key_index,
            account_index,
            private_key,
        })
    }

    /// Resolves credentials from provided config values or environment
    /// variables.
    ///
    /// Config values take precedence. Outside simulation, missing fields and a blank
    /// `private_key` fall back to the variables in [`credential_env_vars`].
    /// With `simulation` and `cfg(madsim)`, only config values apply.
    /// `LIGHTER_API_KEY_INDEX` is
    /// the per-account API key slot (0..=254), separate from any hex public
    /// key the venue reports for that slot.
    /// ECDSA credentials use the Lighter Core address domain.
    ///
    /// # Errors
    ///
    /// Returns an error if any resolved numeric field cannot be parsed, if the
    /// account index exceeds the signed range, or if the API private key is not
    /// a valid ECDSA or Schnorr hex private key.
    pub fn resolve(
        private_key: Option<String>,
        account_index: Option<u64>,
        api_key_index: Option<u8>,
        environment: LighterEnvironment,
    ) -> anyhow::Result<Option<Self>> {
        Self::resolve_for_deployment(
            private_key,
            account_index,
            api_key_index,
            LighterDeployment::Lighter,
            environment,
        )
    }

    /// Resolves credentials for a deployment from provided config values or environment variables.
    ///
    /// Config values take precedence. Outside simulation, missing fields and a blank
    /// `private_key` fall back to the variables in [`credential_env_vars_for_deployment`].
    /// With `simulation` and `cfg(madsim)`, only config values apply.
    /// ECDSA credentials use the selected deployment's address domain.
    ///
    /// # Errors
    ///
    /// Returns an error if any resolved numeric field cannot be parsed, if the account index
    /// exceeds the signed range, or if the API private key is not a valid ECDSA or Schnorr hex key.
    pub fn resolve_for_deployment(
        private_key: Option<String>,
        account_index: Option<u64>,
        api_key_index: Option<u8>,
        deployment: LighterDeployment,
        environment: LighterEnvironment,
    ) -> anyhow::Result<Option<Self>> {
        let (api_key_var, api_secret_var, account_index_var) =
            credential_env_vars_for_deployment(deployment, environment);

        let private_key = private_key.filter(|s| !s.trim().is_empty());

        if cfg!(all(feature = "simulation", madsim)) {
            return credential_from_resolved_values(
                api_key_index,
                account_index,
                private_key,
                deployment,
                api_key_var,
                api_secret_var,
                account_index_var,
            );
        }

        let api_key_index = resolve_api_key_index(api_key_index, api_key_var)?;
        let account_index = resolve_account_index(account_index, account_index_var)?;
        let api_secret =
            get_or_env_var_opt(private_key, api_secret_var).filter(|s| !s.trim().is_empty());

        credential_from_resolved_values(
            api_key_index,
            account_index,
            api_secret,
            deployment,
            api_key_var,
            api_secret_var,
            account_index_var,
        )
    }

    /// Returns the Lighter API key index.
    #[must_use]
    pub const fn api_key_index(&self) -> u8 {
        self.api_key_index
    }

    /// Returns the Lighter account index.
    #[must_use]
    pub const fn account_index(&self) -> i64 {
        self.account_index
    }

    /// Returns the Schnorr private key for Lighter signing.
    ///
    /// # Errors
    ///
    /// Returns an error if the credential uses ECDSA.
    pub fn private_key(&self) -> anyhow::Result<PrivateKey> {
        match &self.private_key {
            ApiKey::Schnorr(key) => Ok(key.clone()),
            ApiKey::Ecdsa(_) => anyhow::bail!("Lighter credential uses an ECDSA private key"),
        }
    }

    /// Prepares the credential to sign one L2 transaction.
    ///
    /// Call before reserving a transaction nonce so a Schnorr random source failure cannot
    /// consume that nonce.
    ///
    /// # Errors
    ///
    /// Returns an error if the Schnorr random source fails.
    pub fn tx_signer(&self) -> anyhow::Result<TxSigner<'_>> {
        TxSigner::new(&self.private_key)
    }

    pub(crate) const fn ecdsa_key(&self) -> Option<&EcdsaPrivateKey> {
        match &self.private_key {
            ApiKey::Ecdsa(key) => Some(key),
            ApiKey::Schnorr(_) => None,
        }
    }
}

#[derive(Clone, ZeroizeOnDrop)]
pub(crate) enum ApiKey {
    Schnorr(PrivateKey),
    Ecdsa(EcdsaPrivateKey),
}

/// Replaces any `auth=<token>` substring with the common redaction marker for logs.
#[must_use]
pub(crate) fn scrub_auth(text: &str) -> String {
    let needle = "auth=";
    if !text.contains(needle) {
        return text.to_string();
    }

    let mut out = String::with_capacity(text.len());
    let mut idx = 0;
    while idx < text.len() {
        if let Some(start) = text[idx..].find(needle) {
            let abs_start = idx + start + needle.len();
            out.push_str(&text[idx..abs_start]);
            let end = text[abs_start..]
                .find(|c: char| c == '&' || c.is_whitespace())
                .map_or(text.len(), |p| abs_start + p);

            if abs_start < end {
                out.push_str(REDACTED);
            }

            idx = end;
        } else {
            out.push_str(&text[idx..]);
            break;
        }
    }

    out
}

fn credential_from_resolved_values(
    api_key_index: Option<u8>,
    account_index: Option<u64>,
    api_secret: Option<String>,
    deployment: LighterDeployment,
    api_key_var: &str,
    api_secret_var: &str,
    account_index_var: &str,
) -> anyhow::Result<Option<Credential>> {
    match (api_key_index, account_index, api_secret) {
        (Some(api_key_index), Some(account_index), Some(api_secret)) => Ok(Some(
            Credential::new_for_deployment(api_key_index, api_secret, account_index, deployment)?,
        )),
        (None, None, None) => Ok(None),
        _ => anyhow::bail!(
            "incomplete Lighter credentials: set {api_key_var}, {api_secret_var}, and {account_index_var}"
        ),
    }
}

fn resolve_api_key_index(value: Option<u8>, env_var: &str) -> anyhow::Result<Option<u8>> {
    match value {
        Some(value) => ensure_api_key_index(value).map(Some),
        None => get_or_env_var_opt(None::<String>, env_var)
            .filter(|s| !s.trim().is_empty())
            .map(|s| parse_api_key_index(&s, env_var))
            .transpose(),
    }
}

fn resolve_account_index(value: Option<u64>, env_var: &str) -> anyhow::Result<Option<u64>> {
    match value {
        Some(value) => Ok(Some(value)),
        None => get_or_env_var_opt(None::<String>, env_var)
            .filter(|s| !s.trim().is_empty())
            .map(|s| {
                s.trim()
                    .parse::<u64>()
                    .with_context(|| format!("{env_var} must be an unsigned integer"))
            })
            .transpose(),
    }
}

fn parse_api_key_index(value: &str, env_var: &str) -> anyhow::Result<u8> {
    let index = value
        .trim()
        .parse::<u8>()
        .with_context(|| format!("{env_var} must be an API key index in 0..=254"))?;
    ensure_api_key_index(index)
}

fn ensure_api_key_index(value: u8) -> anyhow::Result<u8> {
    anyhow::ensure!(value <= 254, "Lighter API key index must be in 0..=254");
    Ok(value)
}

fn decode_private_key_hex(value: &str, deployment: LighterDeployment) -> anyhow::Result<ApiKey> {
    let value = value.trim();
    let hex = value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
        .unwrap_or(value);
    let (pairs, tail) = hex.as_bytes().as_chunks::<2>();
    anyhow::ensure!(
        tail.is_empty() && matches!(pairs.len(), SECRET_KEY_SIZE | SCALAR_BYTES),
        "Lighter API secret must be valid hex encoding a 32-byte ECDSA or 40-byte Schnorr private key"
    );

    let mut bytes = Zeroizing::new([0_u8; SCALAR_BYTES]);
    for (slot, pair) in bytes.iter_mut().zip(pairs) {
        let [byte] = hex::decode_array(pair)
            .map_err(|_| anyhow::anyhow!("Lighter API secret must be valid hex"))?;
        *slot = byte;
    }

    #[cfg(all(feature = "simulation", madsim))]
    anyhow::ensure!(
        bytes[..pairs.len()]
            .iter()
            .all(|byte| *byte == SIMULATION_KEY_BYTE),
        "Lighter simulation only accepts synthetic keys"
    );

    if pairs.len() == SECRET_KEY_SIZE {
        let (scalar, _) = bytes
            .split_first_chunk::<SECRET_KEY_SIZE>()
            .expect("40-byte key buffer");
        let key = EcdsaPrivateKey::from_bytes(*scalar, deployment)?;
        Ok(ApiKey::Ecdsa(key))
    } else {
        Ok(ApiKey::Schnorr(PrivateKey::from_le_bytes_reduce(*bytes)))
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;
    use crate::signing::fixtures::SYNTHETIC_ECDSA_SECRET;

    const PRIVATE_KEY_HEX: &str =
        "0b8e0f63c24d8baacd9d29ad4e9a4b73c4a8d2bb8b16dc4fa9d7c2e1d3a8b1f0e8d3a4c5b6e7f001";

    #[rstest]
    fn test_credential_env_vars_mainnet() {
        assert_eq!(
            credential_env_vars(LighterEnvironment::Mainnet),
            (
                "LIGHTER_API_KEY_INDEX",
                "LIGHTER_API_SECRET",
                "LIGHTER_ACCOUNT_INDEX"
            ),
        );
    }

    #[rstest]
    fn test_credential_env_vars_testnet() {
        assert_eq!(
            credential_env_vars(LighterEnvironment::Testnet),
            (
                "LIGHTER_TESTNET_API_KEY_INDEX",
                "LIGHTER_TESTNET_API_SECRET",
                "LIGHTER_TESTNET_ACCOUNT_INDEX"
            ),
        );
    }

    #[rstest]
    #[case::lighter_mainnet(
        LighterDeployment::Lighter,
        LighterEnvironment::Mainnet,
        (
            "LIGHTER_API_KEY_INDEX",
            "LIGHTER_API_SECRET",
            "LIGHTER_ACCOUNT_INDEX"
        )
    )]
    #[case::lighter_testnet(
        LighterDeployment::Lighter,
        LighterEnvironment::Testnet,
        (
            "LIGHTER_TESTNET_API_KEY_INDEX",
            "LIGHTER_TESTNET_API_SECRET",
            "LIGHTER_TESTNET_ACCOUNT_INDEX"
        )
    )]
    #[case::robinhood_mainnet(
        LighterDeployment::Robinhood,
        LighterEnvironment::Mainnet,
        (
            "LIGHTER_ROBINHOOD_API_KEY_INDEX",
            "LIGHTER_ROBINHOOD_API_SECRET",
            "LIGHTER_ROBINHOOD_ACCOUNT_INDEX"
        )
    )]
    #[case::robinhood_testnet(
        LighterDeployment::Robinhood,
        LighterEnvironment::Testnet,
        (
            "LIGHTER_ROBINHOOD_TESTNET_API_KEY_INDEX",
            "LIGHTER_ROBINHOOD_TESTNET_API_SECRET",
            "LIGHTER_ROBINHOOD_TESTNET_ACCOUNT_INDEX"
        )
    )]
    fn test_credential_env_vars_for_deployment(
        #[case] deployment: LighterDeployment,
        #[case] environment: LighterEnvironment,
        #[case] expected: (&'static str, &'static str, &'static str),
    ) {
        assert_eq!(
            credential_env_vars_for_deployment(deployment, environment),
            expected,
        );
    }

    #[rstest]
    fn test_resolve_with_config_values() {
        let credential = Credential::resolve(
            Some(PRIVATE_KEY_HEX.to_string()),
            Some(12_345),
            Some(4),
            LighterEnvironment::Mainnet,
        )
        .unwrap()
        .unwrap();

        assert_eq!(credential.api_key_index(), 4);
        assert_eq!(credential.account_index(), 12_345);
        assert!(credential.private_key().is_ok());
    }

    #[rstest]
    fn test_credential_from_resolved_values_rejects_partial_values() {
        let err = credential_from_resolved_values(
            Some(4),
            None,
            Some(PRIVATE_KEY_HEX.to_string()),
            LighterDeployment::Lighter,
            LIGHTER_API_KEY_INDEX_VAR,
            LIGHTER_API_SECRET_VAR,
            LIGHTER_ACCOUNT_INDEX_VAR,
        )
        .unwrap_err();

        assert!(err.to_string().contains("incomplete Lighter credentials"));
    }

    #[rstest]
    fn test_resolve_rejects_invalid_api_secret() {
        let err = Credential::resolve(
            Some("not-hex".to_string()),
            Some(12_345),
            Some(4),
            LighterEnvironment::Mainnet,
        )
        .unwrap_err();

        assert!(err.to_string().contains("valid hex"));
    }

    #[rstest]
    #[case::core(LighterDeployment::Lighter, "c7cddbf948d1f78144306ac73f197482fe035c2a")]
    #[case::robinhood(
        LighterDeployment::Robinhood,
        "c928584a7e3c2efba96cc128d0e86e28f6e35ca2"
    )]
    fn test_resolve_ecdsa_uses_deployment(
        #[case] deployment: LighterDeployment,
        #[case] expected_address: &str,
        #[values(LighterEnvironment::Mainnet, LighterEnvironment::Testnet)]
        environment: LighterEnvironment,
    ) {
        let secret = format!("0x{SYNTHETIC_ECDSA_SECRET}");
        let credential = Credential::resolve_for_deployment(
            Some(secret.clone()),
            Some(12_345),
            Some(5),
            deployment,
            environment,
        )
        .unwrap()
        .unwrap();

        assert_eq!(
            credential.ecdsa_key().unwrap().address(),
            hex::decode_array(expected_address).unwrap(),
        );
        assert_eq!(credential.account_index(), 12_345);
        assert_eq!(credential.api_key_index(), 5);
        assert_eq!(
            credential.private_key().unwrap_err().to_string(),
            "Lighter credential uses an ECDSA private key"
        );
        assert!(!format!("{credential:?}").contains(&secret));
    }

    #[rstest]
    #[case::zero("00".repeat(32), "a valid secp256k1 scalar")]
    #[case::overflow("ff".repeat(32), "a valid secp256k1 scalar")]
    #[case::non_hex("gg".repeat(32), "valid hex")]
    #[case::wrong_length("ab".repeat(33), "32-byte ECDSA or 40-byte Schnorr")]
    fn test_invalid_api_secret_is_rejected_without_echo(
        #[case] secret: String,
        #[case] message: &str,
    ) {
        let error = Credential::new(5, secret.clone(), 12_345).unwrap_err();
        let error = format!("{error:#}");
        assert!(error.contains(message), "{error}");
        assert!(!error.contains(&secret));
    }

    #[rstest]
    #[case::lower("0x")]
    #[case::upper("0X")]
    fn test_private_key_accepts_prefixed_hex(#[case] prefix: &str) {
        let input = format!("{prefix}{PRIVATE_KEY_HEX}");
        let credential = Credential::new(4, input, 12_345).unwrap();
        let expected = hex::decode_array(PRIVATE_KEY_HEX).unwrap();

        assert_eq!(credential.private_key().unwrap().to_le_bytes(), expected);
    }

    #[rstest]
    fn test_debug_redacts_api_secret() {
        let credential = Credential::new(4, PRIVATE_KEY_HEX, 12_345).unwrap();

        let dbg_out = format!("{credential:?}");

        assert!(dbg_out.contains(REDACTED));
        assert!(!dbg_out.contains(PRIVATE_KEY_HEX));
    }

    #[rstest]
    #[case::no_auth("no auth here", "no auth here")]
    #[case::short_token("auth=abc", "auth=<redacted>")]
    #[case::long_token("auth=abcdefghijklmnop", "auth=<redacted>")]
    #[case::url_with_ampersand("url?auth=abcdefghijklmnop&other=x", "url?auth=<redacted>&other=x")]
    #[case::empty_token_value("url?auth=&other=x", "url?auth=&other=x")]
    #[case::multiple_auth(
        "first auth=token1 mid auth=token2 end",
        "first auth=<redacted> mid auth=<redacted> end"
    )]
    #[case::trailing_whitespace("auth=tok end", "auth=<redacted> end")]
    #[case::newline_boundary(
        "first auth=token1\nsecond auth=token2",
        "first auth=<redacted>\nsecond auth=<redacted>"
    )]
    fn scrub_auth_redacts_token(#[case] input: &str, #[case] expected: &str) {
        assert_eq!(scrub_auth(input), expected);
    }

    #[rstest]
    fn scrub_auth_empty_input_returns_empty() {
        assert_eq!(scrub_auth(""), "");
    }

    #[cfg(all(feature = "simulation", madsim))]
    mod dst {
        use super::*;
        use crate::config::{LighterDataClientConfig, LighterExecutionClientConfig};

        #[rstest]
        #[case(None)]
        #[case(Some("   ".to_string()))]
        fn missing_credentials_stay_unset(#[case] key: Option<String>) {
            let data = LighterDataClientConfig::default();
            let exec = LighterExecutionClientConfig::default();
            let resolved = Credential::resolve(key, None, None, exec.environment).unwrap();

            assert!(!data.has_credentials());
            assert!(!exec.has_credentials());
            assert!(resolved.is_none());
        }

        #[rstest]
        #[case(5, "02".repeat(40), 1234)]
        #[case(5, "02".repeat(32), 1234)]
        #[case(4, "01".repeat(40), 1234)]
        #[case(5, "01".repeat(40), 1235)]
        fn rejects_non_fixture_credentials(
            #[case] index: u8,
            #[case] key: String,
            #[case] account: u64,
        ) {
            let error = Credential::new(index, key, account).unwrap_err();
            assert_eq!(
                error.to_string(),
                if index == 5 && account == 1234 {
                    "Lighter simulation only accepts synthetic keys"
                } else {
                    "Lighter simulation requires account 1234 and API key index 5"
                }
            );
        }
    }
}
