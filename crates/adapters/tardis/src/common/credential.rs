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

//! Tardis API credential storage.

use std::fmt::Debug;

use nautilus_core::{
    env::get_or_env_var_opt,
    string::secret::{REDACTED, SecretString},
};
use zeroize::ZeroizeOnDrop;

use super::consts::TARDIS_API_KEY;

/// API credentials required for Tardis API requests.
#[derive(Clone, ZeroizeOnDrop)]
pub struct Credential {
    api_key: SecretString,
}

impl Debug for Credential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(Credential))
            .field("api_key", &REDACTED)
            .finish()
    }
}

impl Credential {
    /// Creates a new [`Credential`] instance from the API key.
    #[must_use]
    pub fn new(api_key: impl Into<String>) -> Self {
        Self {
            api_key: SecretString::from(api_key.into()),
        }
    }

    /// Returns the API key associated with this credential.
    #[must_use]
    pub fn api_key(&self) -> &str {
        self.api_key.expose_secret()
    }

    /// Returns a masked version of the API key for logging purposes.
    ///
    /// Shows first 4 and last 4 characters with ellipsis in between.
    /// For keys shorter than 8 characters, shows asterisks only.
    #[must_use]
    pub fn api_key_masked(&self) -> String {
        nautilus_core::string::secret::mask_api_key(self.api_key())
    }

    /// Resolves a credential from the provided value or the `TARDIS_API_KEY`
    /// environment variable.
    #[must_use]
    pub fn resolve(api_key: Option<String>) -> Option<Self> {
        get_or_env_var_opt(api_key, TARDIS_API_KEY).map(Self::new)
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    #[rstest]
    fn test_credential_retains_secret_allocation() {
        let mut api_key = String::with_capacity(256);
        api_key.push_str("test-api-key");
        let allocation = (api_key.as_ptr(), api_key.capacity());

        let mut credential = Credential::new(api_key);
        let retained = std::mem::take(&mut credential.api_key).into_inner();

        assert_eq!(retained, "test-api-key");
        assert_eq!((retained.as_ptr(), retained.capacity()), allocation);
    }

    #[rstest]
    fn test_api_key_masked_short() {
        let credential = Credential::new("short");
        assert_eq!(credential.api_key_masked(), "*****");
    }

    #[rstest]
    fn test_api_key_masked_long() {
        let credential = Credential::new("abcdefghijklmnop");
        assert_eq!(credential.api_key_masked(), "abcd...mnop");
    }

    #[rstest]
    fn test_debug_redaction() {
        let credential = Credential::new("test_api_key");
        let debug_str = format!("{credential:?}");
        assert!(debug_str.contains(REDACTED));
        assert!(!debug_str.contains("test_api_key"));
    }

    #[rstest]
    fn test_resolve_with_explicit_key() {
        let credential = Credential::resolve(Some("my_key".to_string()));
        assert!(credential.is_some());
        assert_eq!(credential.unwrap().api_key(), "my_key");
    }

    #[rstest]
    fn test_resolve_prefers_explicit_over_env() {
        let credential = Credential::resolve(Some("explicit_key".to_string()));
        assert_eq!(credential.unwrap().api_key(), "explicit_key");
    }
}
