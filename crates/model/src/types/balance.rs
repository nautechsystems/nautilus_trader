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

//! Represents an account balance denominated in a particular currency.

use std::fmt::{Debug, Display};

use nautilus_core::correctness::{
    CorrectnessError, CorrectnessResult, CorrectnessResultExt, FAILED,
};
use rust_decimal::Decimal;
use serde::{
    Deserialize, Deserializer, Serialize, Serializer,
    de::IgnoredAny,
    ser::{SerializeSeq, SerializeStruct},
};

use crate::{
    enums::CurrencyType,
    identifiers::InstrumentId,
    types::{Currency, Money, fixed::FIXED_PRECISION, money::MoneyRaw},
};

/// Represents an account balance denominated in a particular currency.
#[derive(Clone, Copy, Serialize)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.model", frozen, eq, from_py_object)
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.model")
)]
pub struct AccountBalance {
    /// The account balance currency.
    pub currency: Currency,
    /// The total account balance.
    pub total: Money,
    /// The account balance locked (assigned to pending orders).
    pub locked: Money,
    /// The account balance free for trading.
    pub free: Money,
}

impl AccountBalance {
    /// Creates a new [`AccountBalance`] instance with correctness checking.
    ///
    /// # Errors
    ///
    /// Returns an error if `total` is not the result of `locked` + `free`.
    ///
    /// # Notes
    ///
    /// PyO3 requires a `Result` type that stacktrace can be printed for errors.
    pub fn new_checked(total: Money, locked: Money, free: Money) -> CorrectnessResult<Self> {
        // Inline checks keep message formatting off this per-update hot path
        if total.currency != locked.currency {
            return Err(CorrectnessError::PredicateViolation {
                message: format!(
                    "`total` currency ({}) != `locked` currency ({})",
                    total.currency, locked.currency
                ),
            });
        }

        if total.currency != free.currency {
            return Err(CorrectnessError::PredicateViolation {
                message: format!(
                    "`total` currency ({}) != `free` currency ({})",
                    total.currency, free.currency
                ),
            });
        }

        if locked.checked_add(free) != Some(total) {
            return Err(CorrectnessError::PredicateViolation {
                message: format!("`total` ({total}) - `locked` ({locked}) != `free` ({free})"),
            });
        }

        Ok(Self {
            currency: total.currency,
            total,
            locked,
            free,
        })
    }

    /// Creates a new [`AccountBalance`] instance.
    ///
    /// # Panics
    ///
    /// Panics if a correctness check fails. See [`AccountBalance::new_checked`] for more details.
    #[must_use]
    pub fn new(total: Money, locked: Money, free: Money) -> Self {
        Self::new_checked(total, locked, free).expect_display(FAILED)
    }

    /// Creates a new [`AccountBalance`] from `total` and `locked` decimal amounts,
    /// deriving `free` in fixed-point so the `total == locked + free` invariant
    /// holds by construction at the currency precision.
    ///
    /// When `total` is non-negative, `locked` is clamped into `[0, total]` so
    /// a transient rounding glitch or overshoot cannot leave `free` negative.
    /// When `total` is negative (spot borrow deficit or underwater margin account),
    /// `locked` is passed through verbatim so venue-reported reserved margin is
    /// preserved and `free` carries the shortfall.
    ///
    /// # Errors
    ///
    /// Returns an error if `total` or `locked` cannot be represented at the currency
    /// precision, or if the derived `free` amount falls outside the representable range.
    pub fn from_total_and_locked(
        total: Decimal,
        locked: Decimal,
        currency: Currency,
    ) -> CorrectnessResult<Self> {
        let total = Money::from_decimal(total, currency)?;
        let locked = Money::from_decimal(locked, currency)?;

        Self::from_money_total_and_locked(total, locked)
    }

    /// Creates a new [`AccountBalance`] from `total` and `free` decimal amounts,
    /// deriving `locked` in fixed-point so the `total == locked + free` invariant
    /// holds by construction at the currency precision.
    ///
    /// When `total` is non-negative, `free` is clamped into `[0, total]` so
    /// a transient PnL overshoot cannot leave `locked` negative. When `total` is
    /// negative, `free` is passed through verbatim so the venue-reported available
    /// amount is preserved and `locked` carries the difference.
    ///
    /// # Errors
    ///
    /// Returns an error if `total` or `free` cannot be represented at the currency
    /// precision, or if the derived `locked` amount falls outside the representable range.
    pub fn from_total_and_free(
        total: Decimal,
        free: Decimal,
        currency: Currency,
    ) -> CorrectnessResult<Self> {
        let total = Money::from_decimal(total, currency)?;
        let free = Money::from_decimal(free, currency)?;
        let clamped_free = if total.is_negative() {
            free
        } else {
            free.clamp(Money::zero(currency), total)
        };

        let locked = total.checked_sub(clamped_free).ok_or_else(|| {
            CorrectnessError::PredicateViolation {
                message: format!(
                    "Derived `locked` exceeds Money bounds for `total` {total} and `free` {clamped_free}"
                ),
            }
        })?;

        Self::new_checked(total, locked, clamped_free)
    }

    /// Creates a balance from native money amounts and derives `free` without rounding.
    ///
    /// Applies the same clamping rules as [`Self::from_total_and_locked`].
    ///
    /// # Errors
    ///
    /// Returns an error if currencies differ or the derived `free` balance exceeds money bounds.
    pub fn from_money_total_and_locked(total: Money, locked: Money) -> CorrectnessResult<Self> {
        if total.currency != locked.currency {
            return Err(CorrectnessError::PredicateViolation {
                message: format!(
                    "`total` currency ({}) != `locked` currency ({})",
                    total.currency, locked.currency
                ),
            });
        }

        let currency = total.currency;

        let clamped_locked = if total.is_negative() {
            locked
        } else {
            locked.clamp(Money::zero(currency), total)
        };

        let free = total.checked_sub(clamped_locked).ok_or_else(|| {
            CorrectnessError::PredicateViolation {
                message: format!(
                    "Derived `free` exceeds Money bounds for `total` {total} and `locked` {clamped_locked}"
                ),
            }
        })?;

        Self::new_checked(total, clamped_locked, free)
    }
}

pub(crate) struct WalletAccountBalances<'a> {
    balances: &'a [AccountBalance],
}

impl<'a> WalletAccountBalances<'a> {
    pub(crate) const fn new(balances: &'a [AccountBalance]) -> Self {
        Self { balances }
    }
}

impl Serialize for WalletAccountBalances<'_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut sequence = serializer.serialize_seq(Some(self.balances.len()))?;
        for balance in self.balances {
            sequence.serialize_element(&WalletAccountBalance(balance))?;
        }

        sequence.end()
    }
}

struct WalletAccountBalance<'a>(&'a AccountBalance);

impl Serialize for WalletAccountBalance<'_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let balance = self.0;
        for money in [balance.total, balance.locked, balance.free] {
            if !has_same_currency_identity(balance.currency, money.currency) {
                return Err(serde::ser::Error::custom(format!(
                    "Wallet account balance currency identity {} does not match {money}",
                    balance.currency
                )));
            }
        }

        let mut state = serializer.serialize_struct("AccountBalance", 8)?;
        state.serialize_field("currency", &balance.currency)?;
        state.serialize_field("total", &balance.total)?;
        state.serialize_field("locked", &balance.locked)?;
        state.serialize_field("free", &balance.free)?;
        state.serialize_field(
            "currency_identity",
            &CurrencyIdentity::from(balance.currency),
        )?;
        state.serialize_field(
            "total_minor",
            &minor_units(balance.total).map_err(serde::ser::Error::custom)?,
        )?;
        state.serialize_field(
            "locked_minor",
            &minor_units(balance.locked).map_err(serde::ser::Error::custom)?,
        )?;
        state.serialize_field(
            "free_minor",
            &minor_units(balance.free).map_err(serde::ser::Error::custom)?,
        )?;
        state.end()
    }
}

#[derive(Serialize, Deserialize)]
struct CurrencyIdentity {
    code: String,
    precision: u8,
    iso4217: u16,
    name: String,
    currency_type: CurrencyType,
}

impl From<Currency> for CurrencyIdentity {
    fn from(currency: Currency) -> Self {
        Self {
            code: currency.code.to_string(),
            precision: currency.precision,
            iso4217: currency.iso4217,
            name: currency.name.to_string(),
            currency_type: currency.currency_type,
        }
    }
}

#[derive(Deserialize)]
struct WalletAccountBalanceOwned {
    #[serde(rename = "currency")]
    _legacy_currency: IgnoredAny,
    #[serde(rename = "total")]
    _legacy_total: IgnoredAny,
    #[serde(rename = "locked")]
    _legacy_locked: IgnoredAny,
    #[serde(rename = "free")]
    _legacy_free: IgnoredAny,
    currency_identity: CurrencyIdentity,
    total_minor: String,
    locked_minor: String,
    free_minor: String,
}

#[derive(Deserialize)]
struct AccountBalanceLegacy {
    currency: Currency,
    total: Money,
    locked: Money,
    free: Money,
}

impl<'de> Deserialize<'de> for AccountBalance {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = serde_json::Value::deserialize(deserializer)?;
        if value
            .as_object()
            .is_some_and(|balance| balance.contains_key("currency_identity"))
        {
            let balance =
                WalletAccountBalanceOwned::deserialize(value).map_err(serde::de::Error::custom)?;
            let currency = Currency::new_checked(
                balance.currency_identity.code,
                balance.currency_identity.precision,
                balance.currency_identity.iso4217,
                balance.currency_identity.name,
                balance.currency_identity.currency_type,
            )
            .map_err(serde::de::Error::custom)?;
            let total = money_from_minor_units(&balance.total_minor, currency)
                .map_err(serde::de::Error::custom)?;
            let locked = money_from_minor_units(&balance.locked_minor, currency)
                .map_err(serde::de::Error::custom)?;
            let free = money_from_minor_units(&balance.free_minor, currency)
                .map_err(serde::de::Error::custom)?;
            Self::new_checked(total, locked, free).map_err(serde::de::Error::custom)
        } else {
            let balance =
                AccountBalanceLegacy::deserialize(value).map_err(serde::de::Error::custom)?;

            for (field, money) in [
                ("total", balance.total),
                ("locked", balance.locked),
                ("free", balance.free),
            ] {
                if balance.currency != money.currency {
                    return Err(serde::de::Error::custom(format!(
                        "`currency` ({}) != `{field}` currency ({})",
                        balance.currency, money.currency
                    )));
                }
            }

            Ok(Self {
                currency: balance.currency,
                total: balance.total,
                locked: balance.locked,
                free: balance.free,
            })
        }
    }
}

fn has_same_currency_identity(left: Currency, right: Currency) -> bool {
    left.code == right.code
        && left.precision == right.precision
        && left.iso4217 == right.iso4217
        && left.name == right.name
        && left.currency_type == right.currency_type
}

#[allow(
    clippy::useless_conversion,
    reason = "i128::from narrows MoneyRaw when high-precision is disabled"
)]
fn minor_units(money: Money) -> Result<String, String> {
    let scale = raw_per_minor(money.currency.precision);
    let raw = i128::from(money.raw());
    if raw % scale != 0 {
        return Err(format!(
            "Wallet money raw value {} is not aligned to currency precision {}",
            money.raw(),
            money.currency.precision
        ));
    }

    Ok((raw / scale).to_string())
}

#[allow(
    clippy::useless_conversion,
    reason = "MoneyRaw::try_from narrows i128 when high-precision is disabled"
)]
fn money_from_minor_units(value: &str, currency: Currency) -> Result<Money, String> {
    let minor = value
        .parse::<i128>()
        .map_err(|e| format!("Invalid wallet money minor units '{value}': {e}"))?;
    let scale = raw_per_minor(currency.precision);

    let raw = minor.checked_mul(scale).ok_or_else(|| {
        format!(
            "Wallet money minor units {minor} overflow at currency precision {}",
            currency.precision
        )
    })?;

    let raw = MoneyRaw::try_from(raw).map_err(|e| {
        format!(
            "Wallet money minor units {minor} exceed the raw range at currency precision {}: {e}",
            currency.precision
        )
    })?;

    Money::from_raw_checked(raw, currency).map_err(|e| e.to_string())
}

fn raw_per_minor(precision: u8) -> i128 {
    10_i128.pow(u32::from(FIXED_PRECISION.saturating_sub(precision)))
}

impl PartialEq for AccountBalance {
    fn eq(&self, other: &Self) -> bool {
        self.total == other.total && self.locked == other.locked && self.free == other.free
    }
}

impl Debug for AccountBalance {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}(total={}, locked={}, free={})",
            stringify!(AccountBalance),
            self.total,
            self.locked,
            self.free,
        )
    }
}

impl Display for AccountBalance {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.model", frozen, eq, from_py_object)
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.model")
)]
/// Represents a margin balance.
///
/// Margin entries have two mutually exclusive scopes:
///
/// - Per-instrument: `instrument_id = Some(id)`. Used for isolated margin and
///   for calculated margin in backtest mode where each instrument carries its
///   own reserve.
/// - Account-wide (cross margin): `instrument_id = None`. Used for venues that
///   report a single aggregate margin per collateral currency (most derivatives
///   venues in cross-margin mode).
pub struct MarginBalance {
    pub initial: Money,
    pub maintenance: Money,
    pub currency: Currency,
    pub instrument_id: Option<InstrumentId>,
}

impl MarginBalance {
    /// Creates a new [`MarginBalance`] instance with correctness checking.
    ///
    /// # Errors
    ///
    /// Returns an error if `initial` and `maintenance` have different currencies.
    ///
    /// # Notes
    ///
    /// PyO3 requires a `Result` type for proper error handling and stacktrace printing in Python.
    pub fn new_checked(
        initial: Money,
        maintenance: Money,
        instrument_id: Option<InstrumentId>,
    ) -> CorrectnessResult<Self> {
        if initial.currency != maintenance.currency {
            return Err(CorrectnessError::PredicateViolation {
                message: format!(
                    "`initial` currency ({}) != `maintenance` currency ({})",
                    initial.currency, maintenance.currency
                ),
            });
        }

        Ok(Self {
            initial,
            maintenance,
            currency: initial.currency,
            instrument_id,
        })
    }

    /// Creates a new [`MarginBalance`] instance.
    ///
    /// # Panics
    ///
    /// Panics if `initial` and `maintenance` have different currencies.
    #[must_use]
    pub fn new(initial: Money, maintenance: Money, instrument_id: Option<InstrumentId>) -> Self {
        Self::new_checked(initial, maintenance, instrument_id).expect_display(FAILED)
    }
}

impl PartialEq for MarginBalance {
    fn eq(&self, other: &Self) -> bool {
        self.initial == other.initial
            && self.maintenance == other.maintenance
            && self.instrument_id == other.instrument_id
    }
}

impl Debug for MarginBalance {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.instrument_id {
            Some(id) => write!(
                f,
                "{}(initial={}, maintenance={}, instrument_id={})",
                stringify!(MarginBalance),
                self.initial,
                self.maintenance,
                id,
            ),
            None => write!(
                f,
                "{}(initial={}, maintenance={}, currency={})",
                stringify!(MarginBalance),
                self.initial,
                self.maintenance,
                self.currency,
            ),
        }
    }
}

impl Display for MarginBalance {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}

#[cfg(test)]
mod tests {
    use nautilus_core::correctness::CorrectnessError;
    use rstest::rstest;
    use rust_decimal::Decimal;
    use rust_decimal_macros::dec;

    use super::{has_same_currency_identity, money_from_minor_units};
    use crate::{
        enums::CurrencyType,
        identifiers::InstrumentId,
        types::{
            AccountBalance, Currency, MarginBalance, Money,
            stubs::{stub_account_balance, stub_margin_balance},
        },
    };

    #[rstest]
    fn test_has_same_currency_identity_requires_every_field() {
        let usd = Currency::USD();

        assert!(has_same_currency_identity(
            usd,
            Currency::new("USD", 2, 840, "United States dollar", CurrencyType::Fiat)
        ));
        assert!(!has_same_currency_identity(
            usd,
            Currency::new("XXX", 2, 840, "United States dollar", CurrencyType::Fiat)
        ));
        assert!(!has_same_currency_identity(
            usd,
            Currency::new("USD", 8, 840, "United States dollar", CurrencyType::Fiat)
        ));
        assert!(!has_same_currency_identity(
            usd,
            Currency::new("USD", 2, 0, "United States dollar", CurrencyType::Fiat)
        ));
        assert!(!has_same_currency_identity(
            usd,
            Currency::new("USD", 2, 840, "US dollar", CurrencyType::Fiat)
        ));
        assert!(!has_same_currency_identity(
            usd,
            Currency::new("USD", 2, 840, "United States dollar", CurrencyType::Crypto)
        ));
    }

    #[rstest]
    fn test_margin_balance_equality_compares_every_field() {
        let instrument_id = InstrumentId::from("AUD/USD.SIM");

        let balance = MarginBalance::new(
            Money::from("100 USD"),
            Money::from("50 USD"),
            Some(instrument_id),
        );

        assert_eq!(
            balance,
            MarginBalance::new(
                Money::from("100 USD"),
                Money::from("50 USD"),
                Some(instrument_id),
            )
        );
        assert_ne!(
            balance,
            MarginBalance::new(
                Money::from("100 USD"),
                Money::from("60 USD"),
                Some(instrument_id),
            )
        );
        assert_ne!(
            balance,
            MarginBalance::new(
                Money::from("200 USD"),
                Money::from("50 USD"),
                Some(instrument_id),
            )
        );
        assert_ne!(
            balance,
            MarginBalance::new(Money::from("100 USD"), Money::from("50 USD"), None)
        );
    }

    #[rstest]
    fn test_account_balance_equality_compares_every_amount() {
        let balance = AccountBalance::new(
            Money::from("100 USD"),
            Money::from("25 USD"),
            Money::from("75 USD"),
        );

        assert_eq!(
            balance,
            AccountBalance::new(
                Money::from("100 USD"),
                Money::from("25 USD"),
                Money::from("75 USD"),
            )
        );
        assert_ne!(
            balance,
            AccountBalance::new(
                Money::from("100 USD"),
                Money::from("50 USD"),
                Money::from("50 USD"),
            )
        );
        assert_ne!(
            balance,
            AccountBalance::new(
                Money::from("200 USD"),
                Money::from("125 USD"),
                Money::from("75 USD"),
            )
        );
    }

    #[rstest]
    fn test_account_balance_equality() {
        let account_balance_1 = stub_account_balance();
        let account_balance_2 = stub_account_balance();
        assert_eq!(account_balance_1, account_balance_2);
    }

    #[rstest]
    fn test_account_balance_debug(stub_account_balance: AccountBalance) {
        let result = format!("{stub_account_balance:?}");
        let expected =
            "AccountBalance(total=1525000.00 USD, locked=25000.00 USD, free=1500000.00 USD)";
        assert_eq!(result, expected);
    }

    #[rstest]
    fn test_account_balance_display(stub_account_balance: AccountBalance) {
        let result = format!("{stub_account_balance}");
        let expected =
            "AccountBalance(total=1525000.00 USD, locked=25000.00 USD, free=1500000.00 USD)";
        assert_eq!(result, expected);
    }

    #[rstest]
    #[case::locked(
        Currency::EUR(),
        Currency::USD(),
        "`total` currency (USD) != `locked` currency (EUR)"
    )]
    #[case::free(
        Currency::USD(),
        Currency::EUR(),
        "`total` currency (USD) != `free` currency (EUR)"
    )]
    fn test_account_balance_new_checked_with_currency_mismatch_returns_error(
        #[case] locked_currency: Currency,
        #[case] free_currency: Currency,
        #[case] message: &str,
    ) {
        let usd = Currency::USD();
        let error = AccountBalance::new_checked(
            Money::new(1000.0, usd),
            Money::new(250.0, locked_currency),
            Money::new(750.0, free_currency),
        )
        .unwrap_err();

        assert_eq!(
            error,
            CorrectnessError::PredicateViolation {
                message: message.to_string(),
            }
        );
    }

    #[rstest]
    #[should_panic(expected = "`total` currency (USD) != `locked` currency (EUR)")]
    fn test_account_balance_new_with_currency_mismatch_panics() {
        let usd = Currency::USD();
        let eur = Currency::EUR();

        let _ = AccountBalance::new(
            Money::new(1000.0, usd),
            Money::new(250.0, eur),
            Money::new(750.0, usd),
        );
    }

    #[rstest]
    #[case::total("100 EUR", "25 USD", "75 USD", "total")]
    #[case::locked("100 USD", "25 EUR", "75 USD", "locked")]
    #[case::free("100 USD", "25 USD", "75 EUR", "free")]
    #[case::all("100 EUR", "25 EUR", "75 EUR", "total")]
    fn test_legacy_account_balance_rejects_currency_mismatch(
        #[case] total: &str,
        #[case] locked: &str,
        #[case] free: &str,
        #[case] field: &str,
    ) {
        let value = serde_json::json!({
            "currency": "USD",
            "total": total,
            "locked": locked,
            "free": free,
        });

        let error = serde_json::from_value::<AccountBalance>(value).unwrap_err();

        assert_eq!(
            error.to_string(),
            format!("`currency` (USD) != `{field}` currency (EUR)")
        );
    }

    #[rstest]
    fn test_legacy_account_balance_preserves_amounts() {
        let value = serde_json::json!({
            "currency": "USD",
            "total": "100 USD",
            "locked": "25 USD",
            "free": "80 USD",
        });

        let balance: AccountBalance = serde_json::from_value(value).unwrap();

        assert_eq!(balance.currency, Currency::USD());
        assert_eq!(balance.total, Money::from("100 USD"));
        assert_eq!(balance.locked, Money::from("25 USD"));
        assert_eq!(balance.free, Money::from("80 USD"));
    }

    #[rstest]
    fn test_money_from_minor_units_rejects_invalid_integer() {
        let error = money_from_minor_units("invalid", Currency::USD()).unwrap_err();

        assert_eq!(
            error,
            "Invalid wallet money minor units 'invalid': invalid digit found in string"
        );
    }

    #[rstest]
    fn test_money_from_minor_units_rejects_scaling_overflow() {
        let value = i128::MAX.to_string();
        let error = money_from_minor_units(&value, Currency::USD()).unwrap_err();

        assert_eq!(
            error,
            format!(
                "Wallet money minor units {} overflow at currency precision 2",
                i128::MAX
            )
        );
    }

    fn parse_dec(s: &str) -> Decimal {
        s.parse().unwrap()
    }

    #[rstest]
    #[case::zero_zero_usd("0", "0")]
    #[case::total_zero_positive_locked_usd("0", "5")]
    #[case::round_usd("1000", "250")]
    #[case::free_is_zero_usd("1000", "1000")]
    #[case::locked_is_zero_usd("1000", "0")]
    #[case::fractional_usd("1234.56", "789.01")]
    #[case::fractional_btc("10.12345678", "2.87654321")]
    #[case::small_btc("0.00000001", "0")]
    #[case::large_usd("1000000000.00", "123.45")]
    #[case::drift_af_btc("10.000000035", "10.000000031")]
    #[case::drift_locked_over_precision_btc("10.000000034999", "0.000000004999")]
    #[case::locked_above_total_usd("100", "150")]
    #[case::locked_above_total_btc("1.50000000", "5.00000000")]
    #[case::negative_locked_usd("100", "-5")]
    #[case::negative_locked_btc("0.50000000", "-0.00000001")]
    #[case::negative_total_with_reserved("-10", "5")]
    #[case::negative_total_negative_locked("-10", "-5")]
    #[case::deep_underwater_with_reserved("-100", "50")]
    fn test_from_total_and_locked_preserves_invariant(
        #[case] total_str: &str,
        #[case] locked_str: &str,
    ) {
        for currency in [Currency::USD(), Currency::BTC()] {
            let total = parse_dec(total_str);
            let locked = parse_dec(locked_str);
            let balance = AccountBalance::from_total_and_locked(total, locked, currency).unwrap();

            assert_eq!(
                balance.total,
                balance.locked + balance.free,
                "invariant violated for total={total}, locked={locked}, currency={}",
                currency.code,
            );

            // When total is non-negative, locked must also be non-negative; when total is
            // negative the constructor passes venue values through so locked may be negative too.
            if !balance.total.is_negative() {
                assert!(
                    !balance.locked.is_negative(),
                    "locked must be non-negative for non-negative total (found raw={})",
                    balance.locked.raw(),
                );
            }

            assert_eq!(balance.total.currency, currency);
            assert_eq!(balance.locked.currency, currency);
            assert_eq!(balance.free.currency, currency);
        }
    }

    #[rstest]
    #[case::zero_zero_usd("0", "0")]
    #[case::round_usd("1000", "750")]
    #[case::free_equals_total_usd("1000", "1000")]
    #[case::free_is_zero_usd("1000", "0")]
    #[case::fractional_usd("1234.56", "444.55")]
    #[case::fractional_btc("10.12345678", "7.24691356")]
    #[case::drift_over_precision_btc("10.000000034999", "9.999999994999")]
    #[case::free_above_total_usd("100", "120")]
    #[case::free_above_total_btc("0.50000000", "0.99999999")]
    #[case::negative_free_usd("100", "-5")]
    #[case::negative_total_usd("-10", "0")]
    #[case::negative_total_positive_free("-10", "5")]
    fn test_from_total_and_free_preserves_invariant(
        #[case] total_str: &str,
        #[case] free_str: &str,
    ) {
        for currency in [Currency::USD(), Currency::BTC()] {
            let total = parse_dec(total_str);
            let free = parse_dec(free_str);
            let balance = AccountBalance::from_total_and_free(total, free, currency).unwrap();

            assert_eq!(
                balance.total,
                balance.locked + balance.free,
                "invariant violated for total={total}, free={free}, currency={}",
                currency.code,
            );

            if !balance.total.is_negative() {
                assert!(
                    !balance.free.is_negative(),
                    "free must be non-negative for non-negative total (found raw={})",
                    balance.free.raw(),
                );
            }

            assert_eq!(balance.total.currency, currency);
            assert_eq!(balance.locked.currency, currency);
            assert_eq!(balance.free.currency, currency);
        }
    }

    #[rstest]
    #[case::usd_basic(dec!(1000.00), dec!(250.00), dec!(1000.00), dec!(250.00), dec!(750.00))]
    #[case::usd_all_free(dec!(500.00), dec!(0.00), dec!(500.00), dec!(0.00), dec!(500.00))]
    #[case::usd_all_locked(dec!(500.00), dec!(500.00), dec!(500.00), dec!(500.00), dec!(0.00))]
    #[case::usd_clamp_above(dec!(100.00), dec!(150.00), dec!(100.00), dec!(100.00), dec!(0.00))]
    #[case::usd_clamp_negative(dec!(100.00), dec!(-5.00), dec!(100.00), dec!(0.00), dec!(100.00))]
    fn test_from_total_and_locked_exact_usd(
        #[case] total_in: Decimal,
        #[case] locked_in: Decimal,
        #[case] expected_total: Decimal,
        #[case] expected_locked: Decimal,
        #[case] expected_free: Decimal,
    ) {
        let usd = Currency::USD();
        let balance = AccountBalance::from_total_and_locked(total_in, locked_in, usd).unwrap();

        assert_eq!(
            balance.total,
            Money::from_decimal(expected_total, usd).unwrap()
        );
        assert_eq!(
            balance.locked,
            Money::from_decimal(expected_locked, usd).unwrap()
        );
        assert_eq!(
            balance.free,
            Money::from_decimal(expected_free, usd).unwrap()
        );
    }

    #[rstest]
    #[case::usd_basic(dec!(1000.00), dec!(750.00), dec!(1000.00), dec!(250.00), dec!(750.00))]
    #[case::usd_all_free(dec!(500.00), dec!(500.00), dec!(500.00), dec!(0.00), dec!(500.00))]
    #[case::usd_all_locked(dec!(500.00), dec!(0.00), dec!(500.00), dec!(500.00), dec!(0.00))]
    #[case::usd_clamp_above(dec!(100.00), dec!(120.00), dec!(100.00), dec!(0.00), dec!(100.00))]
    #[case::usd_clamp_negative(dec!(100.00), dec!(-5.00), dec!(100.00), dec!(100.00), dec!(0.00))]
    fn test_from_total_and_free_exact_usd(
        #[case] total_in: Decimal,
        #[case] free_in: Decimal,
        #[case] expected_total: Decimal,
        #[case] expected_locked: Decimal,
        #[case] expected_free: Decimal,
    ) {
        let usd = Currency::USD();
        let balance = AccountBalance::from_total_and_free(total_in, free_in, usd).unwrap();

        assert_eq!(
            balance.total,
            Money::from_decimal(expected_total, usd).unwrap()
        );
        assert_eq!(
            balance.locked,
            Money::from_decimal(expected_locked, usd).unwrap()
        );
        assert_eq!(
            balance.free,
            Money::from_decimal(expected_free, usd).unwrap()
        );
    }

    // Reproducer for issue #3867: three independent `Money::new` calls at currency
    // precision 8 rounded `(total, locked=amount-af, free=af)` to `1_000_000_003`,
    // `1_000_000_000`, `4` respectively, violating `total == locked + free`.
    #[rstest]
    fn test_from_total_and_locked_issue_3867_drift() {
        let btc = Currency::BTC();
        let af = parse_dec("0.000000035");
        let amount = parse_dec("10") + af;
        let locked = amount - af;

        let balance = AccountBalance::from_total_and_locked(amount, locked, btc).unwrap();

        assert_eq!(balance.total, balance.locked + balance.free);
    }

    #[rstest]
    #[case(dec!(0), dec!(100))]
    #[case(dec!(1), dec!(1000000))]
    #[case(dec!(500), dec!(500000))]
    fn test_from_total_and_locked_non_negative_total_never_leaves_free_negative(
        #[case] total: Decimal,
        #[case] locked: Decimal,
    ) {
        let usd = Currency::USD();
        let balance = AccountBalance::from_total_and_locked(total, locked, usd).unwrap();
        assert!(
            !balance.free.is_negative(),
            "free went negative: total={total}, locked={locked}"
        );
        assert_eq!(balance.total, balance.locked + balance.free);
    }

    #[rstest]
    #[case(dec!(1000.00), dec!(250.00), dec!(750.00))]
    #[case(dec!(0.00), dec!(0.00), dec!(0.00))]
    #[case(dec!(500.00), dec!(500.00), dec!(0.00))]
    #[case(dec!(500.00), dec!(0.00), dec!(500.00))]
    fn test_locked_and_free_forms_agree_when_consistent(
        #[case] total: Decimal,
        #[case] locked: Decimal,
        #[case] free: Decimal,
    ) {
        let usd = Currency::USD();
        let from_locked = AccountBalance::from_total_and_locked(total, locked, usd).unwrap();
        let from_free = AccountBalance::from_total_and_free(total, free, usd).unwrap();
        assert_eq!(from_locked, from_free);
    }

    #[rstest]
    #[case::borrow_deficit(dec!(-100), dec!(50), dec!(-100), dec!(50), dec!(-150))]
    #[case::underwater_no_reserve(dec!(-10), dec!(0), dec!(-10), dec!(0), dec!(-10))]
    #[case::negative_locked_passed_through(dec!(-10), dec!(-5), dec!(-10), dec!(-5), dec!(-5))]
    fn test_from_total_and_locked_preserves_reserved_on_negative_total(
        #[case] total_in: Decimal,
        #[case] locked_in: Decimal,
        #[case] expected_total: Decimal,
        #[case] expected_locked: Decimal,
        #[case] expected_free: Decimal,
    ) {
        let usd = Currency::USD();
        let balance = AccountBalance::from_total_and_locked(total_in, locked_in, usd).unwrap();

        assert_eq!(
            balance.total,
            Money::from_decimal(expected_total, usd).unwrap()
        );
        assert_eq!(
            balance.locked,
            Money::from_decimal(expected_locked, usd).unwrap()
        );
        assert_eq!(
            balance.free,
            Money::from_decimal(expected_free, usd).unwrap()
        );
        assert_eq!(balance.total, balance.locked + balance.free);
    }

    #[rstest]
    #[case::available_below_total(dec!(-100), dec!(-150), dec!(-100), dec!(50), dec!(-150))]
    #[case::available_zero_preserved(dec!(-100), dec!(0), dec!(-100), dec!(-100), dec!(0))]
    fn test_from_total_and_free_preserves_available_on_negative_total(
        #[case] total_in: Decimal,
        #[case] free_in: Decimal,
        #[case] expected_total: Decimal,
        #[case] expected_locked: Decimal,
        #[case] expected_free: Decimal,
    ) {
        let usd = Currency::USD();
        let balance = AccountBalance::from_total_and_free(total_in, free_in, usd).unwrap();

        assert_eq!(
            balance.total,
            Money::from_decimal(expected_total, usd).unwrap()
        );
        assert_eq!(
            balance.locked,
            Money::from_decimal(expected_locked, usd).unwrap()
        );
        assert_eq!(
            balance.free,
            Money::from_decimal(expected_free, usd).unwrap()
        );
        assert_eq!(balance.total, balance.locked + balance.free);
    }

    #[rstest]
    fn test_from_total_and_locked_invalid_decimal_returns_error() {
        let btc = Currency::BTC();
        // 28 leading digits scaled to BTC precision 8 exceeds MoneyRaw bounds, so
        // `Money::from_decimal` rejects it and the error propagates.
        let too_large: Decimal = "79228162514264337593543950335".parse().unwrap();
        let result = AccountBalance::from_total_and_locked(too_large, dec!(0), btc);
        assert!(result.is_err());
    }

    #[rstest]
    fn test_new_checked_extreme_values_returns_error_without_panicking() {
        use crate::types::money::MONEY_MAX;

        // The raw sum of two maximum balances exceeds MoneyRaw; the invariant
        // check must report an error rather than panicking on overflow.
        let usd = Currency::USD();
        let max = Money::new(MONEY_MAX, usd);

        let error = AccountBalance::new_checked(max, max, max).unwrap_err();
        assert!(
            error.to_string().contains("`total`"),
            "unexpected message: {error}"
        );
    }

    #[rstest]
    fn test_from_total_and_locked_extreme_bounds_returns_error() {
        use crate::types::money::{MONEY_MAX, MONEY_MIN};

        // Deriving free = MIN - MAX overflows MoneyRaw (or falls outside its
        // bounds), which must surface as an error rather than a panic.
        let usd = Currency::USD();
        let total = Money::new(MONEY_MIN, usd).as_decimal();
        let locked = Money::new(MONEY_MAX, usd).as_decimal();

        let error = AccountBalance::from_total_and_locked(total, locked, usd).unwrap_err();
        assert!(
            error.to_string().contains("Money"),
            "unexpected message: {error}"
        );
    }

    #[rstest]
    fn test_from_total_and_free_extreme_bounds_returns_error() {
        use crate::types::money::{MONEY_MAX, MONEY_MIN};

        let usd = Currency::USD();
        let total = Money::new(MONEY_MIN, usd).as_decimal();
        let free = Money::new(MONEY_MAX, usd).as_decimal();

        let error = AccountBalance::from_total_and_free(total, free, usd).unwrap_err();
        assert!(
            error.to_string().contains("Money"),
            "unexpected message: {error}"
        );
    }

    #[rstest]
    fn test_margin_balance_equality() {
        let margin_balance_1 = stub_margin_balance();
        let margin_balance_2 = stub_margin_balance();
        assert_eq!(margin_balance_1, margin_balance_2);
    }

    #[rstest]
    fn test_margin_balance_debug(stub_margin_balance: MarginBalance) {
        let display = format!("{stub_margin_balance:?}");
        assert_eq!(
            "MarginBalance(initial=5000.00 USD, maintenance=20000.00 USD, instrument_id=BTCUSDT.COINBASE)",
            display
        );
    }

    #[rstest]
    fn test_margin_balance_display(stub_margin_balance: MarginBalance) {
        let display = format!("{stub_margin_balance}");
        assert_eq!(
            "MarginBalance(initial=5000.00 USD, maintenance=20000.00 USD, instrument_id=BTCUSDT.COINBASE)",
            display
        );
    }

    #[rstest]
    fn test_margin_balance_new_checked_with_currency_mismatch_returns_error() {
        let usd = Currency::USD();
        let eur = Currency::EUR();
        let instrument_id = InstrumentId::from("BTCUSDT.COINBASE");
        let result = MarginBalance::new_checked(
            Money::new(5000.0, usd),
            Money::new(20000.0, eur),
            Some(instrument_id),
        );
        assert!(result.is_err());
    }

    #[rstest]
    #[should_panic(expected = "`initial` currency (USD) != `maintenance` currency (EUR)")]
    fn test_margin_balance_new_with_currency_mismatch_panics() {
        let usd = Currency::USD();
        let eur = Currency::EUR();
        let instrument_id = InstrumentId::from("BTCUSDT.COINBASE");

        let _ = MarginBalance::new(
            Money::new(5000.0, usd),
            Money::new(20000.0, eur),
            Some(instrument_id),
        );
    }

    #[rstest]
    fn test_margin_balance_account_scope_display() {
        let usd = Currency::USD();
        let balance = MarginBalance::new(Money::new(500.0, usd), Money::new(200.0, usd), None);
        assert_eq!(
            "MarginBalance(initial=500.00 USD, maintenance=200.00 USD, currency=USD)",
            format!("{balance}")
        );
    }
}
