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

//! Represents a medium of exchange in a specified denomination with a fixed decimal precision.
//!
//! Handles up to 16 decimals of precision.
//!
//! A struct literal can set a different precision for the same currency code.
//!
//! ```
//! use nautilus_model::types::Currency;
//!
//! let usd = Currency::USD();
//! let currency = Currency {
//!     code: usd.code,
//!     precision: 4,
//!     iso4217: usd.iso4217,
//!     name: usd.name,
//!     currency_type: usd.currency_type,
//! };
//! assert_eq!(currency.precision, 4);
//! assert_eq!(currency.code, usd.code);
//! ```

use std::{
    fmt::{Debug, Display},
    hash::{Hash, Hasher},
    str::FromStr,
};

use nautilus_core::correctness::{
    CorrectnessResult, CorrectnessResultExt, FAILED, check_nonempty_string, check_valid_string_utf8,
};
use serde::{Deserialize, Serialize, Serializer};
use thiserror::Error;
use ustr::Ustr;

#[allow(unused_imports)]
use super::fixed::{FIXED_PRECISION, check_fixed_precision};
use crate::{currencies::CURRENCY_MAP, deserialization::StringInput, enums::CurrencyType};

/// Error returned when a currency cannot be resolved from the model currency map.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum CurrencyLookupError {
    /// A legacy currency-map lock failure.
    ///
    /// Current lookup methods use infallible locks and do not return this variant.
    #[error("Failed to acquire lock on `CURRENCY_MAP`: {reason}")]
    LockFailure {
        /// The legacy lock failure reason.
        reason: String,
    },
    /// The requested currency code is not present in the currency map.
    #[error("Unknown currency: {code}")]
    UnknownCode {
        /// The currency code that was requested.
        code: String,
    },
}

/// Represents a medium of exchange in a specified denomination with a fixed decimal precision.
///
/// Handles up to [`FIXED_PRECISION`] decimals of precision.
#[repr(C)]
#[derive(Clone, Copy, Eq)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.model", frozen, eq, hash, from_py_object)
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.model")
)]
pub struct Currency {
    /// The currency code as an alpha-3 string (e.g., "USD", "EUR").
    pub code: Ustr,
    /// The currency decimal precision.
    pub precision: u8,
    /// The ISO 4217 currency code.
    pub iso4217: u16,
    /// The full name of the currency.
    pub name: Ustr,
    /// The currency type, indicating its category (e.g. Fiat, Crypto).
    pub currency_type: CurrencyType,
}

impl Currency {
    /// Creates a new [`Currency`] instance with correctness checking.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - `code` is not a valid string.
    /// - `name` is the empty string.
    /// - `precision` is invalid outside the valid representable range [0, `FIXED_PRECISION`].
    ///
    /// # Notes
    ///
    /// PyO3 requires a `Result` type for proper error handling and stacktrace printing in Python.
    pub fn new_checked<T: AsRef<str>>(
        code: T,
        precision: u8,
        iso4217: u16,
        name: T,
        currency_type: CurrencyType,
    ) -> CorrectnessResult<Self> {
        let code = code.as_ref();
        let name = name.as_ref();
        check_valid_string_utf8(code, "code")?;
        check_nonempty_string(name, "name")?;
        check_fixed_precision(precision)?;
        Ok(Self {
            code: Ustr::from(code),
            precision,
            iso4217,
            name: Ustr::from(name),
            currency_type,
        })
    }

    /// Creates a new [`Currency`] instance.
    ///
    /// # Panics
    ///
    /// Panics if a correctness check fails. See [`Currency::new_checked`] for more details.
    pub fn new<T: AsRef<str>>(
        code: T,
        precision: u8,
        iso4217: u16,
        name: T,
        currency_type: CurrencyType,
    ) -> Self {
        Self::new_checked(code, precision, iso4217, name, currency_type).expect_display(FAILED)
    }

    /// Register the given `currency` in the internal currency map.
    ///
    /// - If `overwrite` is `true`, any existing currency will be replaced.
    /// - If `overwrite` is `false` and the currency already exists, the operation is a no-op.
    ///
    /// Registered DeFi tokens retain their first name and amount definition, including when
    /// `overwrite` is `true`.
    ///
    /// # Errors
    ///
    /// Returns an error if the amount definition conflicts with a registered DeFi token.
    pub fn register(currency: Self, overwrite: bool) -> CorrectnessResult<()> {
        let mut map = CURRENCY_MAP.lock();

        #[cfg(feature = "defi")]
        if let Some(registered) = crate::defi::currency::check_registration(currency)? {
            map.insert(registered.code.to_string(), registered);
            return Ok(());
        }

        if !overwrite && map.contains_key(currency.code.as_str()) {
            // If overwrite is false and the currency already exists, simply return
            return Ok(());
        }

        // Insert or overwrite the currency in the map
        map.insert(currency.code.to_string(), currency);
        Ok(())
    }

    /// Attempts to parse a [`Currency`] from a string, returning `None` if not found.
    pub fn try_from_str(s: &str) -> Option<Self> {
        let map_guard = CURRENCY_MAP.lock();
        map_guard.get(s).copied()
    }

    /// Checks if the currency identified by the given `code` is a fiat currency.
    ///
    /// # Errors
    ///
    /// Returns an error if a currency with the given `code` does not exist.
    pub fn is_fiat(code: &str) -> Result<bool, CurrencyLookupError> {
        let currency = Self::from_str(code)?;
        Ok(currency.currency_type == CurrencyType::Fiat)
    }

    /// Checks if the currency identified by the given `code` is a cryptocurrency.
    ///
    /// # Errors
    ///
    /// Returns an error if a currency with the given `code` does not exist.
    pub fn is_crypto(code: &str) -> Result<bool, CurrencyLookupError> {
        let currency = Self::from_str(code)?;
        Ok(currency.currency_type == CurrencyType::Crypto)
    }

    /// Checks if the currency identified by the given `code` is a commodity (such as a precious
    /// metal).
    ///
    /// # Errors
    ///
    /// Returns an error if a currency with the given `code` does not exist.
    pub fn is_commodity_backed(code: &str) -> Result<bool, CurrencyLookupError> {
        let currency = Self::from_str(code)?;
        Ok(currency.currency_type == CurrencyType::CommodityBacked)
    }

    /// Returns a currency from the internal map or creates a new crypto currency if not found.
    ///
    /// This is a convenience method for adapters that need to handle unknown currencies
    /// (e.g., newly listed assets on exchanges). If the currency code is not found in the
    /// internal map, a new cryptocurrency is created with:
    /// - 8 decimal precision
    /// - ISO 4217 code of 0
    /// - `CurrencyType::Crypto`
    ///
    /// The newly created currency is automatically registered in the internal map.
    #[must_use]
    pub fn get_or_create_crypto<T: AsRef<str>>(code: T) -> Self {
        let code_str = code.as_ref();
        Self::try_from_str(code_str).unwrap_or_else(|| {
            let currency = Self::new(code_str, 8, 0, code_str, CurrencyType::Crypto);
            if let Err(e) = Self::register(currency, false) {
                log::error!("Failed to register currency '{code_str}': {e}");

                #[cfg(feature = "defi")]
                if let Some((registered, _)) = crate::defi::currency::lookup(currency.code) {
                    return registered;
                }
            }

            currency
        })
    }

    /// Gets or creates a cryptocurrency with context logging.
    ///
    /// This is a convenience wrapper around [`Currency::get_or_create_crypto`] that:
    /// - Trims whitespace from the currency code
    /// - Handles empty strings with a fallback to USDT
    /// - Provides optional context for logging
    ///
    /// Used by exchange adapters for consistent currency handling across parsing operations.
    ///
    /// # Arguments
    ///
    /// * `code` - The currency code (will be trimmed)
    /// * `context` - Optional context for logging (e.g., "balance detail", "instrument")
    #[must_use]
    pub fn get_or_create_crypto_with_context<T: AsRef<str>>(
        code: T,
        context: Option<&str>,
    ) -> Self {
        let trimmed = code.as_ref().trim();
        let ctx = context.unwrap_or("unknown");

        if trimmed.is_empty() {
            log::warn!(
                "get_or_create_crypto_with_context called with empty code (context: {ctx}), using USDT as fallback"
            );
            return Self::USDT();
        }

        Self::get_or_create_crypto(trimmed)
    }
}

impl PartialEq for Currency {
    fn eq(&self, other: &Self) -> bool {
        self.code == other.code
    }
}

impl Hash for Currency {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.code.hash(state);
    }
}

impl Debug for Currency {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}(code='{}', precision={}, iso4217={}, name='{}', currency_type={})",
            stringify!(Currency),
            self.code,
            self.precision,
            self.iso4217,
            self.name,
            self.currency_type,
        )
    }
}

impl Display for Currency {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.code)
    }
}

impl FromStr for Currency {
    type Err = CurrencyLookupError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let map_guard = CURRENCY_MAP.lock();
        map_guard
            .get(s)
            .copied()
            .ok_or_else(|| CurrencyLookupError::UnknownCode {
                code: s.to_string(),
            })
    }
}

impl<T: AsRef<str>> From<T> for Currency {
    fn from(value: T) -> Self {
        match Self::from_str(value.as_ref()) {
            Ok(currency) => currency,
            Err(e) => panic!("{FAILED}: {e}"),
        }
    }
}

impl Serialize for Currency {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        self.code.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Currency {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let StringInput(currency_str) = Deserialize::deserialize(deserializer)?;
        Self::from_str(currency_str.as_ref()).map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::hash_map::DefaultHasher,
        hash::{Hash, Hasher},
        str::FromStr,
    };

    use rstest::rstest;

    use crate::{
        enums::CurrencyType,
        types::{Currency, CurrencyLookupError},
    };

    #[rstest]
    fn test_debug() {
        let currency = Currency::AUD();
        assert_eq!(
            format!("{currency:?}"),
            "Currency(code='AUD', precision=2, iso4217=36, name='Australian dollar', currency_type=FIAT)".to_string()
        );
    }

    #[rstest]
    fn test_display() {
        let currency = Currency::AUD();
        assert_eq!(format!("{currency}"), "AUD");
    }

    #[rstest]
    #[should_panic(expected = "code")]
    fn test_invalid_currency_code() {
        let _ = Currency::new("", 2, 840, "United States dollar", CurrencyType::Fiat);
    }

    #[cfg(not(feature = "defi"))]
    #[rstest]
    #[should_panic(expected = "Condition failed: `precision` exceeded maximum `FIXED_PRECISION`")]
    fn test_invalid_precision() {
        // Precision greater than maximum (use 19 which exceeds even defi precision of 18)
        let _ = Currency::new("USD", 19, 840, "United States dollar", CurrencyType::Fiat);
    }

    #[cfg(feature = "defi")]
    #[rstest]
    #[should_panic(expected = "Condition failed: `precision` exceeded maximum `WEI_PRECISION`")]
    fn test_invalid_precision() {
        // Precision greater than maximum (use 19 which exceeds even defi precision of 18)
        let _ = Currency::new("ETH", 19, 0, "Ethereum", CurrencyType::Crypto);
    }

    #[rstest]
    fn test_register_no_overwrite() {
        let currency1 = Currency::new("TEST1", 2, 999, "Test Currency 1", CurrencyType::Fiat);
        Currency::register(currency1, false).unwrap();

        let currency2 = Currency::new(
            "TEST1",
            2,
            999,
            "Test Currency 2 Updated",
            CurrencyType::Fiat,
        );

        Currency::register(currency2, false).unwrap();

        let found = Currency::try_from_str("TEST1").unwrap();
        assert_eq!(found.name.as_str(), "Test Currency 1");
    }

    #[rstest]
    fn test_register_with_overwrite() {
        let currency1 = Currency::new("TEST2", 2, 998, "Test Currency 2", CurrencyType::Fiat);
        Currency::register(currency1, false).unwrap();

        let currency2 = Currency::new(
            "TEST2",
            2,
            998,
            "Test Currency 2 Overwritten",
            CurrencyType::Fiat,
        );

        Currency::register(currency2, true).unwrap();

        let found = Currency::try_from_str("TEST2").unwrap();
        assert_eq!(found.name.as_str(), "Test Currency 2 Overwritten");
    }

    #[rstest]
    fn test_new_for_fiat() {
        let currency = Currency::new("AUD", 2, 36, "Australian dollar", CurrencyType::Fiat);
        assert_eq!(currency, currency);
        assert_eq!(currency.code.as_str(), "AUD");
        assert_eq!(currency.precision, 2);
        assert_eq!(currency.iso4217, 36);
        assert_eq!(currency.name.as_str(), "Australian dollar");
        assert_eq!(currency.currency_type, CurrencyType::Fiat);
    }

    #[rstest]
    fn test_new_for_crypto() {
        let currency = Currency::new("ETH", 8, 0, "Ether", CurrencyType::Crypto);
        assert_eq!(currency, currency);
        assert_eq!(currency.code.as_str(), "ETH");
        assert_eq!(currency.precision, 8);
        assert_eq!(currency.iso4217, 0);
        assert_eq!(currency.name.as_str(), "Ether");
        assert_eq!(currency.currency_type, CurrencyType::Crypto);
    }

    #[rstest]
    fn test_try_from_str_valid() {
        let test_currency = Currency::new("TEST", 2, 999, "Test Currency", CurrencyType::Fiat);
        Currency::register(test_currency, true).unwrap();

        let currency = Currency::try_from_str("TEST");
        assert!(currency.is_some());
        assert_eq!(currency.unwrap(), test_currency);
    }

    #[rstest]
    fn test_try_from_str_invalid() {
        let invalid_currency = Currency::try_from_str("INVALID");
        assert!(invalid_currency.is_none());
    }

    #[rstest]
    fn test_currency_identity_uses_only_code() {
        let original = Currency::USD();
        let other_metadata =
            Currency::new("USD", 8, 100, "Completely Different", CurrencyType::Crypto);

        let mut original_hash = DefaultHasher::new();
        let mut other_hash = DefaultHasher::new();
        original.hash(&mut original_hash);
        other_metadata.hash(&mut other_hash);

        assert_eq!(original, other_metadata);
        assert_eq!(original_hash.finish(), other_hash.finish());
        assert_eq!(serde_json::to_string(&other_metadata).unwrap(), "\"USD\"");
    }

    #[rstest]
    fn test_is_fiat() {
        let currency = Currency::new("TESTFIAT", 2, 840, "Test Fiat", CurrencyType::Fiat);
        Currency::register(currency, true).unwrap();

        let result = Currency::is_fiat("TESTFIAT");
        assert!(result.is_ok());
        assert!(
            result.unwrap(),
            "Expected TESTFIAT to be recognized as fiat"
        );
    }

    #[rstest]
    fn test_is_crypto() {
        let currency = Currency::new("TESTCRYPTO", 8, 0, "Test Crypto", CurrencyType::Crypto);
        Currency::register(currency, true).unwrap();

        let result = Currency::is_crypto("TESTCRYPTO");
        assert!(result.is_ok());
        assert!(
            result.unwrap(),
            "Expected TESTCRYPTO to be recognized as crypto"
        );
    }

    #[rstest]
    fn test_is_commodity_backed() {
        let currency = Currency::new("TESTGOLD", 5, 0, "Test Gold", CurrencyType::CommodityBacked);
        Currency::register(currency, true).unwrap();

        let result = Currency::is_commodity_backed("TESTGOLD");
        assert!(result.is_ok());
        assert!(
            result.unwrap(),
            "Expected TESTGOLD to be recognized as commodity-backed"
        );
    }

    #[rstest]
    fn test_is_fiat_unknown_currency() {
        let err = Currency::is_fiat("NON_EXISTENT").unwrap_err();
        assert_eq!(
            err,
            CurrencyLookupError::UnknownCode {
                code: "NON_EXISTENT".to_string()
            }
        );
        assert_eq!(err.to_string(), "Unknown currency: NON_EXISTENT");
    }

    #[rstest]
    #[case(Currency::is_fiat)]
    #[case(Currency::is_crypto)]
    #[case(Currency::is_commodity_backed)]
    fn test_currency_classification_unknown_code_returns_typed_error(
        #[case] classify: fn(&str) -> Result<bool, CurrencyLookupError>,
    ) {
        let err = classify("UNKNOWN_CLASSIFICATION").unwrap_err();

        assert_eq!(
            err,
            CurrencyLookupError::UnknownCode {
                code: "UNKNOWN_CLASSIFICATION".to_string()
            }
        );
        assert_eq!(err.to_string(), "Unknown currency: UNKNOWN_CLASSIFICATION");
    }

    #[rstest]
    fn test_from_str_unknown_code_returns_typed_error() {
        let err = Currency::from_str("UNKNOWN_FROM_STR").unwrap_err();

        assert_eq!(
            err,
            CurrencyLookupError::UnknownCode {
                code: "UNKNOWN_FROM_STR".to_string()
            }
        );
        assert_eq!(err.to_string(), "Unknown currency: UNKNOWN_FROM_STR");
    }

    #[rstest]
    fn test_currency_lookup_error_legacy_lock_failure_display() {
        let err = CurrencyLookupError::LockFailure {
            reason: "legacy lock failure".to_string(),
        };

        assert_eq!(
            err,
            CurrencyLookupError::LockFailure {
                reason: "legacy lock failure".to_string()
            }
        );
        assert_eq!(
            err.to_string(),
            "Failed to acquire lock on `CURRENCY_MAP`: legacy lock failure"
        );
    }

    #[rstest]
    #[should_panic(expected = "Unknown currency: UNKNOWN_FROM_PANIC")]
    fn test_from_unknown_code_panics_with_display_error() {
        let _: Currency = Currency::from("UNKNOWN_FROM_PANIC");
    }

    #[rstest]
    fn test_serialization_deserialization() {
        let currency = Currency::USD();
        let serialized = serde_json::to_string(&currency).unwrap();
        let deserialized: Currency = serde_json::from_str(&serialized).unwrap();
        assert_eq!(currency, deserialized);
    }

    #[rstest]
    fn test_get_or_create_crypto_existing() {
        // Test with an existing currency (BTC is in the default map)
        let currency = Currency::get_or_create_crypto("BTC");
        assert_eq!(currency.code.as_str(), "BTC");
        assert_eq!(currency.currency_type, CurrencyType::Crypto);
    }

    #[rstest]
    fn test_get_or_create_crypto_new() {
        // Test with a non-existent currency code
        let currency = Currency::get_or_create_crypto("NEWCOIN");
        assert_eq!(currency.code.as_str(), "NEWCOIN");
        assert_eq!(currency.precision, 8);
        assert_eq!(currency.iso4217, 0);
        assert_eq!(currency.name.as_str(), "NEWCOIN");
        assert_eq!(currency.currency_type, CurrencyType::Crypto);

        // Verify it was registered and can be retrieved
        let retrieved = Currency::try_from_str("NEWCOIN");
        assert!(retrieved.is_some());
        assert_eq!(retrieved.unwrap(), currency);
    }

    #[rstest]
    fn test_get_or_create_crypto_idempotent() {
        // First call creates and registers
        let currency1 = Currency::get_or_create_crypto("TESTCOIN");

        // Second call should retrieve the same currency
        let currency2 = Currency::get_or_create_crypto("TESTCOIN");

        assert_eq!(currency1, currency2);
    }

    #[rstest]
    fn test_get_or_create_crypto_with_ustr() {
        use ustr::Ustr;

        // Test that it works with Ustr (via AsRef<str>)
        let code = Ustr::from("USTRCOIN");
        let currency = Currency::get_or_create_crypto(code);
        assert_eq!(currency.code.as_str(), "USTRCOIN");
        assert_eq!(currency.currency_type, CurrencyType::Crypto);
    }

    #[rstest]
    fn test_get_or_create_crypto_with_context_valid() {
        let result = Currency::get_or_create_crypto_with_context("BTC", Some("test context"));
        assert_eq!(result, Currency::BTC());
    }

    #[rstest]
    fn test_get_or_create_crypto_with_context_empty() {
        let result = Currency::get_or_create_crypto_with_context("", Some("test context"));
        assert_eq!(result, Currency::USDT());
    }

    #[rstest]
    fn test_get_or_create_crypto_with_context_whitespace() {
        let result = Currency::get_or_create_crypto_with_context("  ", Some("test context"));
        assert_eq!(result, Currency::USDT());
    }

    #[rstest]
    fn test_get_or_create_crypto_with_context_unknown() {
        // Unknown codes should create a new Currency, preserving newly listed assets
        let result = Currency::get_or_create_crypto_with_context("NEWCOIN", Some("test context"));
        assert_eq!(result.code.as_str(), "NEWCOIN");
        assert_eq!(result.precision, 8);
    }
}
