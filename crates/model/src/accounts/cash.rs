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

//! A cash account that cannot hold leveraged positions.
//!
//! # Balance locking
//!
//! The account tracks locked balances per `(InstrumentId, Currency)` to support
//! instruments that lock different currencies depending on order side.
//! The portfolio computes locks for open orders as follows:
//! - BUY orders lock quote currency (cost of purchase), unless marked `reduce_only`.
//! - SELL orders lock base currency (assets being sold), unless marked `reduce_only`.
//! - Negative-price SELL orders also lock the cash disposal cost, including `reduce_only` orders.
//!
//! Instruments that model no base currency (binary options, equities, and the other types whose
//! `base_currency()` is `None`) have no asset to reserve, so a SELL locks only a negative-price
//! disposal cost, when present. Inventory availability for those instruments is not
//! tracked or checked locally, including across concurrent SELLs, and is left to the venue,
//! whose rejections arrive through the normal order lifecycle.
//!
//! Callers must clear all existing locks via [`CashAccount::clear_balance_locked`]
//! before applying new locks. This prevents stale currency entries when order
//! compositions change.
//!
//! # Graceful degradation
//!
//! When total locked exceeds total balance (e.g., due to venue/client state latency),
//! the account clamps locked to total rather than raising an error. This yields zero
//! free balance, preventing new orders while avoiding crashes in live trading.

use std::{
    fmt::Display,
    ops::{Deref, DerefMut},
};

use ahash::AHashMap;
use serde::{Deserialize, Serialize};

use crate::{
    accounts::{
        Account,
        base::{self, BaseAccount},
    },
    enums::{AccountType, OrderSide},
    events::{AccountState, OrderFilled},
    identifiers::InstrumentId,
    instruments::{Instrument, InstrumentAny},
    position::Position,
    types::{AccountBalance, Currency, Money, Price, Quantity},
};

/// Represents a cash account that cannot hold leveraged positions.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.model", from_py_object)
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.model")
)]
pub struct CashAccount {
    /// The account state shared by every account type.
    pub base: BaseAccount,
    /// Indicates if a balance may go negative.
    pub allow_borrowing: bool,
    /// Per-(instrument, currency) locked balances (transient, not persisted).
    #[serde(skip, default)]
    pub balances_locked: AHashMap<(InstrumentId, Currency), Money>,
}

impl CashAccount {
    /// Creates a new [`CashAccount`] instance.
    #[must_use]
    pub fn new(event: AccountState, calculate_account_state: bool, allow_borrowing: bool) -> Self {
        Self {
            base: BaseAccount::new(event, calculate_account_state),
            allow_borrowing,
            balances_locked: AHashMap::new(),
        }
    }

    #[must_use]
    pub(crate) fn clone_without_events(&self) -> Self {
        Self {
            base: self.base.clone_without_events(),
            allow_borrowing: self.allow_borrowing,
            balances_locked: self.balances_locked.clone(),
        }
    }

    /// Updates the locked balance for the given instrument and currency.
    ///
    /// # Errors
    ///
    /// Returns an error if `locked` is negative, its precision differs from the balance
    /// precision, or the reservations cannot produce a valid balance. The balance and
    /// reservations are left unchanged when an error is returned.
    pub fn update_balance_locked(
        &mut self,
        instrument_id: InstrumentId,
        locked: Money,
    ) -> anyhow::Result<()> {
        base::update_balance_locked(
            &mut self.base.balances,
            &mut self.balances_locked,
            instrument_id,
            locked,
        )
    }

    /// Clears all locked balances for the given instrument ID.
    pub fn clear_balance_locked(&mut self, instrument_id: InstrumentId) {
        base::clear_balance_locked(
            &mut self.base.balances,
            &mut self.balances_locked,
            instrument_id,
        );
    }

    /// Updates the account balances, enforcing borrowing constraints.
    ///
    /// # Errors
    ///
    /// Returns an error if `allow_borrowing` is false and any balance has a negative total.
    pub fn update_balances(&mut self, balances: &[AccountBalance]) -> anyhow::Result<()> {
        if !self.allow_borrowing {
            for balance in balances {
                if balance.total.is_negative() {
                    anyhow::bail!(
                        "Cash account balance would become negative: {} {} (borrowing not allowed for {})",
                        balance.total.as_decimal(),
                        balance.currency.code,
                        self.id
                    );
                }
            }
        }

        self.base.update_balances(balances);
        Ok(())
    }

    #[must_use]
    pub fn is_cash_account(&self) -> bool {
        self.account_type == AccountType::Cash
    }

    #[must_use]
    pub fn is_margin_account(&self) -> bool {
        self.account_type == AccountType::Margin
    }

    #[must_use]
    pub const fn is_unleveraged(&self) -> bool {
        true
    }

    /// Recalculates the account balance for the specified currency based on per-instrument locks.
    ///
    /// Sums all per-instrument locked amounts for the currency and updates the balance.
    /// If the total locked exceeds the total balance, clamps to total (free = 0).
    pub fn recalculate_balance(&mut self, currency: Currency) {
        base::recalculate_balance(&mut self.base.balances, &self.balances_locked, currency);
    }
}

impl Account for CashAccount {
    impl_account_base_members!();

    fn is_cash_account(&self) -> bool {
        self.account_type == AccountType::Cash
    }

    fn is_margin_account(&self) -> bool {
        self.account_type == AccountType::Margin
    }

    fn apply(&mut self, event: AccountState) -> anyhow::Result<()> {
        self.check_event_account_id(&event)?;
        if !self.allow_borrowing {
            for balance in &event.balances {
                if balance.total.is_negative() {
                    anyhow::bail!(
                        "Cannot apply account state: balance would be negative {} {} \
                        (borrowing not allowed for {})",
                        balance.total.as_decimal(),
                        balance.currency.code,
                        self.id
                    );
                }
            }
        }

        // Only clear locks when the venue reports a fresh balance snapshot
        if event.is_reported && !event.balances.is_empty() {
            self.balances_locked.clear();
        }

        self.base_apply(event);
        Ok(())
    }

    fn calculate_balance_locked(
        &self,
        instrument: &InstrumentAny,
        side: OrderSide,
        quantity: Quantity,
        price: Price,
        use_quote_for_inverse: Option<bool>,
    ) -> anyhow::Result<Money> {
        if side == OrderSide::Sell && price.is_negative() && instrument.base_currency().is_none() {
            return self.base_calculate_balance_locked(
                instrument,
                OrderSide::Buy,
                quantity,
                -price,
                use_quote_for_inverse,
            );
        }

        self.base_calculate_balance_locked(instrument, side, quantity, price, use_quote_for_inverse)
    }

    fn calculate_pnls(
        &self,
        instrument: &InstrumentAny,
        fill: &OrderFilled,
        position: Option<Position>,
    ) -> anyhow::Result<Vec<Money>> {
        self.base_calculate_pnls(instrument, fill, position)
    }
}

impl Deref for CashAccount {
    type Target = BaseAccount;

    fn deref(&self) -> &Self::Target {
        &self.base
    }
}

impl DerefMut for CashAccount {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.base
    }
}

impl PartialEq for CashAccount {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

impl Eq for CashAccount {}

impl Display for CashAccount {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "CashAccount(id={}, type={}, base={})",
            self.id,
            self.account_type,
            self.base_currency.map_or_else(
                || "None".to_string(),
                |base_currency| format!("{}", base_currency.code)
            ),
        )
    }
}

#[cfg(test)]
mod tests {
    use ahash::AHashSet;
    use indexmap::IndexMap;
    use rstest::rstest;
    use rust_decimal::Decimal;
    use rust_decimal_macros::dec;

    use crate::{
        accounts::{Account, CashAccount, stubs::*},
        enums::{AccountType, CurrencyType, LiquiditySide, OrderSide, OrderType},
        events::{AccountState, account::stubs::*, order::spec::OrderFilledSpec},
        fees::MakerTakerFeeRates,
        identifiers::{AccountId, InstrumentId, position_id::PositionId, stubs::uuid4},
        instruments::{
            BinaryOption, Commodity, CryptoFuture, CryptoPerpetual, CurrencyPair, Equity,
            Instrument, InstrumentAny, stubs::*,
        },
        orders::{builder::OrderTestBuilder, stubs::TestOrderEventStubs},
        position::Position,
        types::{AccountBalance, Currency, Money, Price, Quantity},
    };

    #[rstest]
    fn test_account_type_predicates(cash_account: CashAccount) {
        assert!(cash_account.is_cash_account());
        assert!(!cash_account.is_margin_account());
        assert!(cash_account.is_unleveraged());
        assert!(Account::is_cash_account(&cash_account));
        assert!(!Account::is_margin_account(&cash_account));
    }

    #[rstest]
    fn test_equality_compares_account_ids(cash_account_state: AccountState) {
        let account = CashAccount::new(cash_account_state.clone(), true, false);
        let same = CashAccount::new(cash_account_state.clone(), true, false);
        let mut other_state = cash_account_state;
        other_state.account_id = AccountId::from("OTHER-001");
        let other = CashAccount::new(other_state, true, false);

        assert_eq!(account, same);
        assert_ne!(account, other);
    }

    #[rstest]
    fn test_display(cash_account: CashAccount) {
        assert_eq!(
            format!("{cash_account}"),
            "CashAccount(id=SIM-001, type=CASH, base=USD)"
        );
    }

    #[rstest]
    fn test_calculate_balance_locked_buy_at_negative_price_reserves_nothing(
        mut cash_account: CashAccount,
        commodity_gold: Commodity,
    ) {
        let instrument = InstrumentAny::Commodity(commodity_gold);
        assert!(
            instrument.allows_negative_price(),
            "fixture must admit a negative price for this case to arise"
        );

        let locked = cash_account
            .calculate_balance_locked(
                &instrument,
                OrderSide::Buy,
                Quantity::from("1"),
                Price::from("-10.00"),
                None,
            )
            .unwrap();

        assert_eq!(locked, Money::from("0.00 USD"));

        // Storing it must not trip the non-negative invariant in `update_balance_locked`.
        cash_account
            .update_balance_locked(instrument.id(), locked)
            .unwrap();
    }

    #[rstest]
    #[case::whole("3", "-7.00", dec!(21))]
    #[case::fractional("0.3", "-0.02", dec!(0.006))]
    #[case::subcurrency("0.3", "-0.00000001", dec!(0.000000003))]
    fn test_calculate_balance_locked_negative_price_sell_reserves_disposal_cost(
        #[case] quantity: &str,
        #[case] price: &str,
        #[case] expected: Decimal,
        cash_account: CashAccount,
        mut commodity_gold: Commodity,
    ) {
        commodity_gold.price_precision = 8;
        commodity_gold.price_increment = Price::from("0.00000001");
        commodity_gold.size_precision = 1;
        commodity_gold.size_increment = Quantity::from("0.1");
        let instrument = InstrumentAny::Commodity(commodity_gold);

        let locked = cash_account
            .calculate_balance_locked(
                &instrument,
                OrderSide::Sell,
                Quantity::from(quantity),
                Price::from(price),
                None,
            )
            .unwrap();

        assert_eq!(
            locked,
            Money::from_decimal_native(expected, Currency::USD()).unwrap()
        );
    }

    #[rstest]
    fn test_calculate_balance_locked_buy_at_positive_price_reserves_the_notional(
        cash_account: CashAccount,
        commodity_gold: Commodity,
    ) {
        let instrument = InstrumentAny::Commodity(commodity_gold);

        let locked = cash_account
            .calculate_balance_locked(
                &instrument,
                OrderSide::Buy,
                Quantity::from("1"),
                Price::from("10.00"),
                None,
            )
            .unwrap();

        assert_eq!(locked, Money::from("10.00 USD"));
    }

    #[rstest]
    fn test_calculated_account_state_returns_field_value(cash_account_state: AccountState) {
        assert!(
            CashAccount::new(cash_account_state.clone(), true, false).calculated_account_state()
        );
        assert!(!CashAccount::new(cash_account_state, false, false).calculated_account_state());
    }

    #[rstest]
    fn test_instantiate_single_asset_cash_account(
        cash_account: CashAccount,
        cash_account_state: AccountState,
    ) {
        assert_eq!(cash_account.id, AccountId::from("SIM-001"));
        assert_eq!(cash_account.account_type, AccountType::Cash);
        assert_eq!(cash_account.base_currency, Some(Currency::from("USD")));
        assert_eq!(cash_account.last_event(), Some(cash_account_state.clone()));
        assert_eq!(cash_account.events(), vec![cash_account_state]);
        assert_eq!(cash_account.event_count(), 1);
        assert_eq!(
            cash_account.balance_total(None),
            Some(Money::from("1525000 USD"))
        );
        assert_eq!(
            cash_account.balance_free(None),
            Some(Money::from("1500000 USD"))
        );
        assert_eq!(
            cash_account.balance_locked(None),
            Some(Money::from("25000 USD"))
        );
        let mut balances_total_expected = IndexMap::new();
        balances_total_expected.insert(Currency::from("USD"), Money::from("1525000 USD"));
        assert_eq!(cash_account.balances_total(), balances_total_expected);
        let mut balances_free_expected = IndexMap::new();
        balances_free_expected.insert(Currency::from("USD"), Money::from("1500000 USD"));
        assert_eq!(cash_account.balances_free(), balances_free_expected);
        let mut balances_locked_expected = IndexMap::new();
        balances_locked_expected.insert(Currency::from("USD"), Money::from("25000 USD"));
        assert_eq!(cash_account.balances_locked(), balances_locked_expected);
    }

    #[rstest]
    fn test_instantiate_multi_asset_cash_account(
        cash_account_multi: CashAccount,
        cash_account_state_multi: AccountState,
    ) {
        assert_eq!(cash_account_multi.id, AccountId::from("SIM-001"));
        assert_eq!(cash_account_multi.account_type, AccountType::Cash);
        assert_eq!(
            cash_account_multi.last_event(),
            Some(cash_account_state_multi.clone())
        );
        assert_eq!(cash_account_state_multi.base_currency, None);
        assert_eq!(cash_account_multi.events(), vec![cash_account_state_multi]);
        assert_eq!(cash_account_multi.event_count(), 1);
        assert_eq!(
            cash_account_multi.balance_total(Some(Currency::BTC())),
            Some(Money::from("10 BTC"))
        );
        assert_eq!(
            cash_account_multi.balance_total(Some(Currency::ETH())),
            Some(Money::from("20 ETH"))
        );
        assert_eq!(
            cash_account_multi.balance_free(Some(Currency::BTC())),
            Some(Money::from("10 BTC"))
        );
        assert_eq!(
            cash_account_multi.balance_free(Some(Currency::ETH())),
            Some(Money::from("20 ETH"))
        );
        assert_eq!(
            cash_account_multi.balance_locked(Some(Currency::BTC())),
            Some(Money::from("0 BTC"))
        );
        assert_eq!(
            cash_account_multi.balance_locked(Some(Currency::ETH())),
            Some(Money::from("0 ETH"))
        );
        let mut balances_total_expected = IndexMap::new();
        balances_total_expected.insert(Currency::from("BTC"), Money::from("10 BTC"));
        balances_total_expected.insert(Currency::from("ETH"), Money::from("20 ETH"));
        assert_eq!(cash_account_multi.balances_total(), balances_total_expected);
        let mut balances_free_expected = IndexMap::new();
        balances_free_expected.insert(Currency::from("BTC"), Money::from("10 BTC"));
        balances_free_expected.insert(Currency::from("ETH"), Money::from("20 ETH"));
        assert_eq!(cash_account_multi.balances_free(), balances_free_expected);
        let mut balances_locked_expected = IndexMap::new();
        balances_locked_expected.insert(Currency::from("BTC"), Money::from("0 BTC"));
        balances_locked_expected.insert(Currency::from("ETH"), Money::from("0 ETH"));
        assert_eq!(
            cash_account_multi.balances_locked(),
            balances_locked_expected
        );
    }

    #[rstest]
    fn test_cash_account_balances_preserve_insertion_order(cash_account_multi: CashAccount) {
        // Locks in IndexMap iteration order for BaseAccount.balances:
        // currencies appear in the same order as the AccountState.balances
        // Vec they were initialized from. Drives the deterministic ordering
        // of regenerated AccountState events in portfolio::manager.
        let keys: Vec<Currency> = cash_account_multi.balances().keys().copied().collect();
        assert_eq!(keys, vec![Currency::from("BTC"), Currency::from("ETH")]);

        let totals: Vec<(Currency, Money)> =
            cash_account_multi.balances_total().into_iter().collect();
        assert_eq!(
            totals,
            vec![
                (Currency::from("BTC"), Money::from("10 BTC")),
                (Currency::from("ETH"), Money::from("20 ETH")),
            ]
        );
    }

    #[rstest]
    fn test_apply_given_new_state_event_updates_correctly(
        mut cash_account_multi: CashAccount,
        cash_account_state_multi: AccountState,
        cash_account_state_multi_changed_btc: AccountState,
    ) {
        // Apply second account event
        cash_account_multi
            .apply(cash_account_state_multi_changed_btc.clone())
            .unwrap();
        assert_eq!(
            cash_account_multi.last_event(),
            Some(cash_account_state_multi_changed_btc.clone())
        );
        assert_eq!(
            *cash_account_multi.events,
            vec![
                cash_account_state_multi,
                cash_account_state_multi_changed_btc
            ]
        );
        assert_eq!(cash_account_multi.event_count(), 2);
        assert_eq!(
            cash_account_multi.balance_total(Some(Currency::BTC())),
            Some(Money::from("9 BTC"))
        );
        assert_eq!(
            cash_account_multi.balance_free(Some(Currency::BTC())),
            Some(Money::from("8.5 BTC"))
        );
        assert_eq!(
            cash_account_multi.balance_locked(Some(Currency::BTC())),
            Some(Money::from("0.5 BTC"))
        );
        assert_eq!(
            cash_account_multi.balance_total(Some(Currency::ETH())),
            Some(Money::from("20 ETH"))
        );
        assert_eq!(
            cash_account_multi.balance_free(Some(Currency::ETH())),
            Some(Money::from("20 ETH"))
        );
        assert_eq!(
            cash_account_multi.balance_locked(Some(Currency::ETH())),
            Some(Money::from("0 ETH"))
        );
    }

    #[rstest]
    fn test_calculate_balance_locked_buy(
        cash_account_million_usd: CashAccount,
        audusd_sim: CurrencyPair,
    ) {
        let balance_locked = cash_account_million_usd
            .calculate_balance_locked(
                &audusd_sim.into_any(),
                OrderSide::Buy,
                Quantity::from("1000000"),
                Price::from("0.8"),
                None,
            )
            .unwrap();
        assert_eq!(balance_locked, Money::from("800000 USD"));
    }

    #[rstest]
    #[case(OrderSide::Buy, "0.01", "0.001234 USD")]
    #[case(OrderSide::Sell, "0.0001", "0.0001 AUD")]
    fn test_balance_locked_preserves_native_precision(
        mut cash_account_million_usd: CashAccount,
        audusd_sim: CurrencyPair,
        #[case] side: OrderSide,
        #[case] qty: &str,
        #[case] expected: &str,
    ) {
        let instrument = audusd_sim.into_any();
        let locked = cash_account_million_usd
            .calculate_balance_locked(
                &instrument,
                side,
                Quantity::from(qty),
                Price::from("0.1234"),
                None,
            )
            .unwrap();
        cash_account_million_usd
            .update_balance_locked(instrument.id(), locked)
            .unwrap();
        let expected = Money::from_str_exact(expected).unwrap();

        assert_eq!(locked, expected);
        assert_eq!(
            cash_account_million_usd.balances_locked[&(instrument.id(), expected.currency)],
            expected,
        );

        if side == OrderSide::Buy {
            assert_eq!(
                cash_account_million_usd
                    .balance(Some(Currency::USD()))
                    .copied(),
                Some(AccountBalance::new(
                    Money::from("1000000 USD"),
                    expected,
                    Money::from_str_exact("999999.998766 USD").unwrap(),
                )),
            );
        }
    }

    #[rstest]
    #[case::profit("0 USD", "1000000.000001 USD")]
    #[case::fee("0.000001 USD", "1000000 USD")]
    fn test_fill_cash_flows_preserve_micro_profit_and_fee(
        mut cash_account_million_usd: CashAccount,
        audusd_sim: CurrencyPair,
        #[case] fee: &str,
        #[case] expected: &str,
    ) {
        let instrument = audusd_sim.into_any();
        let fee = Money::from_str_exact(fee).unwrap();
        let mut cash_flows = Vec::new();

        for (side, price, commission) in [
            (OrderSide::Buy, "0.1234", fee),
            (OrderSide::Sell, "0.1235", Money::zero(Currency::USD())),
        ] {
            let fill = OrderFilledSpec::builder()
                .instrument_id(instrument.id())
                .order_side(side)
                .last_qty(Quantity::from("0.01"))
                .last_px(Price::from(price))
                .commission(commission)
                .build();
            let pnls = cash_account_million_usd
                .calculate_pnls(&instrument, &fill, None)
                .unwrap();
            let current = cash_account_million_usd.balance_total(None).unwrap();
            let total = current
                .checked_add(pnls[0])
                .unwrap()
                .checked_sub(commission)
                .unwrap();
            let balance = AccountBalance::new(total, Money::zero(Currency::USD()), total);
            cash_account_million_usd
                .update_balances(&[balance])
                .unwrap();
            cash_flows.extend(pnls);
        }

        let expected = Money::from_str_exact(expected).unwrap();
        assert_eq!(
            cash_flows,
            vec![
                Money::from_str_exact("-0.001234 USD").unwrap(),
                Money::from_str_exact("0.001235 USD").unwrap(),
            ],
        );
        assert_eq!(
            cash_account_million_usd.balance(None).copied(),
            Some(AccountBalance::new(
                expected,
                Money::zero(Currency::USD()),
                expected
            )),
        );
    }

    #[rstest]
    fn test_calculate_balance_locked_buy_returns_error_for_unrepresentable_notional(
        cash_account_million_usd: CashAccount,
        audusd_sim: CurrencyPair,
    ) {
        let result = cash_account_million_usd.calculate_balance_locked(
            &audusd_sim.into_any(),
            OrderSide::Buy,
            Quantity::from("100000000"),
            Price::from("100000000"),
            None,
        );

        assert!(result.is_err());
    }

    #[rstest]
    fn test_calculate_balance_locked_buy_quanto_uses_settlement_currency(
        cash_account_million_usd: CashAccount,
        ethbtc_quanto: CryptoFuture,
    ) {
        let balance_locked = cash_account_million_usd
            .calculate_balance_locked(
                &ethbtc_quanto.into_any(),
                OrderSide::Buy,
                Quantity::from("5"),
                Price::from("0.036"),
                None,
            )
            .unwrap();
        assert_eq!(balance_locked, Money::from("0.18 USDT"));
    }

    #[rstest]
    #[case(false, Money::from("0.002 BTC"))]
    #[case(true, Money::from("100 USD"))]
    fn test_calculate_balance_locked_buy_inverse_respects_quote_flag(
        #[case] use_quote_for_inverse: bool,
        #[case] expected: Money,
        cash_account_million_usd: CashAccount,
        btcusd_inverse_perp: CryptoPerpetual,
    ) {
        let balance_locked = cash_account_million_usd
            .calculate_balance_locked(
                &btcusd_inverse_perp.into_any(),
                OrderSide::Buy,
                Quantity::from("100"),
                Price::from("50000"),
                Some(use_quote_for_inverse),
            )
            .unwrap();
        assert_eq!(balance_locked, expected);
    }

    #[rstest]
    fn test_calculate_balance_locked_sell(
        cash_account_million_usd: CashAccount,
        audusd_sim: CurrencyPair,
    ) {
        let balance_locked = cash_account_million_usd
            .calculate_balance_locked(
                &audusd_sim.into_any(),
                OrderSide::Sell,
                Quantity::from("1000000"),
                Price::from("0.8"),
                None,
            )
            .unwrap();
        assert_eq!(balance_locked, Money::from("1000000 AUD"));
    }

    #[rstest]
    fn test_calculate_balance_locked_sell_no_base_currency(
        cash_account_million_usd: CashAccount,
        equity_aapl: Equity,
    ) {
        let balance_locked = cash_account_million_usd
            .calculate_balance_locked(
                &equity_aapl.into_any(),
                OrderSide::Sell,
                Quantity::from("100"),
                Price::from("1500.0"),
                None,
            )
            .unwrap();
        assert_eq!(balance_locked, Money::zero(Currency::USD()));
    }

    #[rstest]
    fn test_calculate_balance_locked_sell_binary_option_reserves_nothing(
        cash_account_million_usd: CashAccount,
        binary_option: BinaryOption,
    ) {
        // BinaryOption::base_currency() is None: there is no modeled asset to reserve, so a
        // SELL must not reserve quote collateral.
        let balance_locked = cash_account_million_usd
            .calculate_balance_locked(
                &InstrumentAny::BinaryOption(binary_option),
                OrderSide::Sell,
                Quantity::from("5.00"),
                Price::from("0.500"),
                None,
            )
            .unwrap();
        assert_eq!(balance_locked, Money::zero(Currency::USDC()));
    }

    #[rstest]
    fn test_calculate_balance_locked_buy_no_base_currency_still_reserves_notional(
        cash_account_million_usd: CashAccount,
        binary_option: BinaryOption,
    ) {
        let balance_locked = cash_account_million_usd
            .calculate_balance_locked(
                &binary_option.into_any(),
                OrderSide::Buy,
                Quantity::from("5"),
                Price::from("0.500"),
                None,
            )
            .unwrap();
        assert_eq!(balance_locked, Money::new(2.5, Currency::USDC()));
    }

    #[rstest]
    fn test_calculate_pnls_for_single_currency_cash_account(
        cash_account_million_usd: CashAccount,
        audusd_sim: CurrencyPair,
    ) {
        let audusd_sim = InstrumentAny::CurrencyPair(audusd_sim);
        let order = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(audusd_sim.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1000000"))
            .build();
        let fill = TestOrderEventStubs::filled(
            &order,
            &audusd_sim,
            None,
            Some(PositionId::new("P-123456")),
            Some(Price::from("0.8")),
            None,
            None,
            None,
            None,
            Some(AccountId::from("SIM-001")),
        );
        let position = Position::new(&audusd_sim, fill.clone().into());
        let fill_owned: crate::events::OrderFilled = fill.into();
        let pnls = cash_account_million_usd
            .calculate_pnls(&audusd_sim, &fill_owned, Some(position))
            .unwrap();
        assert_eq!(pnls, vec![Money::from("-800000 USD")]);
    }

    #[cfg(feature = "defi")]
    #[rstest]
    fn test_fill_cash_flows_reject_unrepresentable_foreign_commission(
        cash_account: CashAccount,
        audusd_sim: CurrencyPair,
    ) {
        let instrument = audusd_sim.into_any();
        let fill = OrderFilledSpec::builder()
            .instrument_id(instrument.id())
            .last_qty(Quantity::from("0.01"))
            .last_px(Price::from("0.1234"))
            .commission(Money::from_raw(
                100_000_000_000_000_000_000_000_000_001,
                Currency::EUR(),
            ))
            .build();

        let error = cash_account
            .calculate_pnls(&instrument, &fill, None)
            .unwrap_err();

        assert_eq!(
            error.to_string(),
            "position input exceeds exact Decimal representation"
        );
    }

    #[rstest]
    fn test_fill_cash_flows_preserve_sub_cent_base_and_quote(
        cash_account_multi: CashAccount,
        audusd_sim: CurrencyPair,
    ) {
        let instrument = audusd_sim.into_any();
        let fill = OrderFilledSpec::builder()
            .instrument_id(instrument.id())
            .order_side(OrderSide::Buy)
            .last_qty(Quantity::from("0.0001"))
            .last_px(Price::from("0.1234"))
            .commission(Money::zero(Currency::USD()))
            .build();

        let pnls = cash_account_multi
            .calculate_pnls(&instrument, &fill, None)
            .unwrap();

        assert_eq!(
            pnls,
            vec![
                Money::from_str_exact("0.0001 AUD").unwrap(),
                Money::from_str_exact("-0.00001234 USD").unwrap(),
            ],
        );
    }

    #[rstest]
    fn test_calculate_pnls_for_multi_currency_cash_account_btcusdt(
        cash_account_multi: CashAccount,
        currency_pair_btcusdt: CurrencyPair,
    ) {
        let btcusdt = InstrumentAny::CurrencyPair(currency_pair_btcusdt.clone());
        let order1 = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(currency_pair_btcusdt.id)
            .side(OrderSide::Sell)
            .quantity(Quantity::from("0.5"))
            .build();
        let fill1 = TestOrderEventStubs::filled(
            &order1,
            &btcusdt,
            None,
            Some(PositionId::new("P-123456")),
            Some(Price::from("45500.00")),
            None,
            None,
            None,
            None,
            Some(AccountId::from("SIM-001")),
        );
        let position = Position::new(&btcusdt, fill1.clone().into());
        let fill1_owned: crate::events::OrderFilled = fill1.into();
        let result1 = cash_account_multi
            .calculate_pnls(&btcusdt, &fill1_owned, Some(position.clone()))
            .unwrap();
        let order2 = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(currency_pair_btcusdt.id)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("0.5"))
            .build();
        let fill2 = TestOrderEventStubs::filled(
            &order2,
            &btcusdt,
            None,
            Some(PositionId::new("P-123456")),
            Some(Price::from("45500.00")),
            None,
            None,
            None,
            None,
            Some(AccountId::from("SIM-001")),
        );
        let fill2_owned: crate::events::OrderFilled = fill2.into();
        let result2 = cash_account_multi
            .calculate_pnls(
                &currency_pair_btcusdt.into_any(),
                &fill2_owned,
                Some(position),
            )
            .unwrap();
        // use hash set to ignore order of results
        let result1_set: AHashSet<Money> = result1.into_iter().collect();
        let result1_expected: AHashSet<Money> =
            vec![Money::from("22750 USDT"), Money::from("-0.5 BTC")]
                .into_iter()
                .collect();
        let result2_set: AHashSet<Money> = result2.into_iter().collect();
        let result2_expected: AHashSet<Money> =
            vec![Money::from("-22750 USDT"), Money::from("0.5 BTC")]
                .into_iter()
                .collect();
        assert_eq!(result1_set, result1_expected);
        assert_eq!(result2_set, result2_expected);
    }

    #[rstest]
    #[case(false, Money::from("-0.00218331 BTC"))]
    #[case(true, Money::from("-25.0 USD"))]
    fn test_calculate_commission_for_inverse_maker_crypto(
        #[case] use_quote_for_inverse: bool,
        #[case] expected: Money,
        cash_account_million_usd: CashAccount,
        btcusd_bybit: CryptoPerpetual,
    ) {
        let fee_rates = MakerTakerFeeRates::new(dec!(-0.00025), dec!(0.00075));
        let result = cash_account_million_usd
            .calculate_commission(
                &btcusd_bybit.into_any(),
                Quantity::from("100000"),
                Price::from("11450.50"),
                LiquiditySide::Maker,
                fee_rates,
                Some(use_quote_for_inverse),
            )
            .unwrap();
        assert_eq!(result, expected);
    }

    #[rstest]
    fn test_calculate_commission_for_taker_fx(
        cash_account_million_usd: CashAccount,
        audusd_sim: CurrencyPair,
    ) {
        let fee_rates = MakerTakerFeeRates::new(dec!(0.00002), dec!(0.00002));
        let result = cash_account_million_usd
            .calculate_commission(
                &audusd_sim.into_any(),
                Quantity::from("1500000"),
                Price::from("0.8005"),
                LiquiditySide::Taker,
                fee_rates,
                None,
            )
            .unwrap();
        assert_eq!(result, Money::from("24.02 USD"));
    }

    #[rstest]
    fn test_calculate_commission_crypto_taker(
        cash_account_million_usd: CashAccount,
        btcusd_bybit: CryptoPerpetual,
    ) {
        let fee_rates = MakerTakerFeeRates::new(dec!(-0.00025), dec!(0.00075));
        let result = cash_account_million_usd
            .calculate_commission(
                &btcusd_bybit.into_any(),
                Quantity::from("100000"),
                Price::from("11450.50"),
                LiquiditySide::Taker,
                fee_rates,
                None,
            )
            .unwrap();
        assert_eq!(result, Money::from("0.00654993 BTC"));
    }

    #[rstest]
    fn test_calculate_commission_fx_taker(cash_account_million_usd: CashAccount) {
        let instrument = usdjpy_idealpro();
        let fee_rates = MakerTakerFeeRates::new(dec!(0.00002), dec!(0.00002));
        let result = cash_account_million_usd
            .calculate_commission(
                &instrument.into_any(),
                Quantity::from("2200000"),
                Price::from("120.310"),
                LiquiditySide::Taker,
                fee_rates,
                None,
            )
            .unwrap();
        assert_eq!(result, Money::from("5294 JPY"));
    }

    #[rstest]
    fn test_update_balance_locked_per_instrument_currency(
        mut cash_account_multi: CashAccount,
        currency_pair_btcusdt: CurrencyPair,
    ) {
        assert!(cash_account_multi.balances_locked.is_empty());

        let instrument_id = currency_pair_btcusdt.id;

        let usdt_lock = Money::from("1000 USDT");
        cash_account_multi
            .update_balance_locked(instrument_id, usdt_lock)
            .unwrap();

        let btc_lock = Money::from("0.5 BTC");
        cash_account_multi
            .update_balance_locked(instrument_id, btc_lock)
            .unwrap();
        assert_eq!(cash_account_multi.balances_locked.len(), 2);
        assert_eq!(
            cash_account_multi
                .balances_locked
                .get(&(instrument_id, Currency::USDT())),
            Some(&usdt_lock)
        );
        assert_eq!(
            cash_account_multi
                .balances_locked
                .get(&(instrument_id, Currency::BTC())),
            Some(&btc_lock)
        );
    }

    #[rstest]
    fn test_clear_balance_locked_removes_all_currencies_for_instrument(
        mut cash_account_multi: CashAccount,
        currency_pair_btcusdt: CurrencyPair,
    ) {
        let instrument_id = currency_pair_btcusdt.id;

        cash_account_multi
            .update_balance_locked(instrument_id, Money::from("1000 USDT"))
            .unwrap();
        cash_account_multi
            .update_balance_locked(instrument_id, Money::from("0.5 BTC"))
            .unwrap();
        assert_eq!(cash_account_multi.balances_locked.len(), 2);

        cash_account_multi.clear_balance_locked(instrument_id);

        assert!(cash_account_multi.balances_locked.is_empty());
    }

    #[rstest]
    fn test_clear_balance_locked_only_removes_target_instrument(
        mut cash_account_multi: CashAccount,
        currency_pair_btcusdt: CurrencyPair,
    ) {
        let btcusdt_id = currency_pair_btcusdt.id;
        let ethusdt_id = InstrumentId::from("ETHUSDT.BINANCE");

        cash_account_multi
            .update_balance_locked(btcusdt_id, Money::from("1000 USDT"))
            .unwrap();
        cash_account_multi
            .update_balance_locked(ethusdt_id, Money::from("500 USDT"))
            .unwrap();
        assert_eq!(cash_account_multi.balances_locked.len(), 2);

        cash_account_multi.clear_balance_locked(btcusdt_id);
        assert_eq!(cash_account_multi.balances_locked.len(), 1);
        assert_eq!(
            cash_account_multi
                .balances_locked
                .get(&(ethusdt_id, Currency::USDT())),
            Some(&Money::from("500 USDT"))
        );
    }

    #[rstest]
    fn test_recalculate_balance_clamps_when_locked_exceeds_total(
        mut cash_account_multi: CashAccount,
        currency_pair_btcusdt: CurrencyPair,
    ) {
        let initial_balance = *cash_account_multi.balance(Some(Currency::BTC())).unwrap();
        assert_eq!(initial_balance.total, Money::from("10 BTC"));

        // Lock more than total to simulate latency/state mismatch
        let instrument_id = currency_pair_btcusdt.id;
        cash_account_multi
            .update_balance_locked(instrument_id, Money::from("15 BTC"))
            .unwrap();

        let balance = cash_account_multi.balance(Some(Currency::BTC())).unwrap();
        assert_eq!(balance.total, Money::from("10 BTC"));
        assert_eq!(balance.locked, Money::from("10 BTC"));
        assert_eq!(balance.free, Money::from("0 BTC"));
    }

    #[rstest]
    fn test_recalculate_balance_sums_multiple_instrument_locks(
        mut cash_account_multi: CashAccount,
    ) {
        let btcusdt_id = InstrumentId::from("BTCUSDT.BINANCE");
        let btceth_id = InstrumentId::from("BTCETH.BINANCE");

        cash_account_multi
            .update_balance_locked(btcusdt_id, Money::from("3 BTC"))
            .unwrap();
        cash_account_multi
            .update_balance_locked(btceth_id, Money::from("2 BTC"))
            .unwrap();

        let balance = cash_account_multi.balance(Some(Currency::BTC())).unwrap();
        assert_eq!(balance.total, Money::from("10 BTC"));
        assert_eq!(balance.locked, Money::from("5 BTC"));
        assert_eq!(balance.free, Money::from("5 BTC"));
    }

    #[rstest]
    fn test_update_balance_locked_precision_mismatch_preserves_state(
        mut cash_account_multi: CashAccount,
    ) {
        let instrument_id = InstrumentId::from("BTCUSDT.BINANCE");
        let btc = Currency::BTC();
        cash_account_multi
            .update_balance_locked(instrument_id, Money::from("3 BTC"))
            .unwrap();
        let balance_before = *cash_account_multi.balance(Some(btc)).unwrap();
        let locks_before = cash_account_multi.balances_locked.clone();
        let mismatched_btc =
            Currency::new("BTC", btc.precision - 1, 0, "Bitcoin", CurrencyType::Crypto);
        let locked = Money::from_decimal(Decimal::from(2), mismatched_btc).unwrap();

        let error = cash_account_multi
            .update_balance_locked(instrument_id, locked)
            .unwrap_err();

        assert_eq!(
            error.to_string(),
            "Cannot update BTC reservation: precision 7 differed from balance precision 8"
        );
        assert_eq!(cash_account_multi.balance(Some(btc)), Some(&balance_before));
        assert_eq!(cash_account_multi.balances_locked, locks_before);
    }

    #[rstest]
    fn test_recalculate_balance_no_clamp_when_total_negative_borrowing() {
        // Create account with negative balance (simulating borrowing)
        let negative_balance_event = AccountState::new(
            AccountId::from("SIM-001"),
            AccountType::Cash,
            vec![AccountBalance::new(
                Money::from("-1000 USD"), // Negative total (borrowed)
                Money::from("0 USD"),
                Money::from("-1000 USD"),
            )],
            vec![],
            true,
            uuid4(),
            0.into(),
            0.into(),
            Some(Currency::USD()),
        );

        let mut account = CashAccount::new(negative_balance_event, false, true);
        let instrument_id = InstrumentId::from("EURUSD.SIM");

        account
            .update_balance_locked(instrument_id, Money::from("500 USD"))
            .unwrap();

        // Locked not clamped to negative total, free = total - locked
        let balance = account.balance(Some(Currency::USD())).unwrap();
        assert_eq!(balance.total, Money::from("-1000 USD"));
        assert_eq!(balance.locked, Money::from("500 USD"));
        assert_eq!(balance.free, Money::from("-1500 USD"));
    }

    #[rstest]
    fn test_update_balances_rejects_negative_total_when_borrowing_disabled(
        mut cash_account: CashAccount,
    ) {
        let usd = Currency::USD();
        let balances_before = cash_account.balances();

        let result = cash_account.update_balances(&[AccountBalance::new(
            Money::from("-500 USD"),
            Money::zero(usd),
            Money::from("-500 USD"),
        )]);

        assert_eq!(
            result.unwrap_err().to_string(),
            "Cash account balance would become negative: -500.00 USD (borrowing not allowed for SIM-001)"
        );
        assert_eq!(cash_account.balances(), balances_before);
    }

    #[rstest]
    fn test_update_balances_accepts_negative_total_when_borrowing_enabled(
        mut cash_account_borrowing: CashAccount,
    ) {
        let usd = Currency::USD();

        let balance = AccountBalance::new(
            Money::from("-500 USD"),
            Money::zero(usd),
            Money::from("-500 USD"),
        );

        cash_account_borrowing.update_balances(&[balance]).unwrap();

        assert_eq!(cash_account_borrowing.balance(Some(usd)), Some(&balance));
    }

    #[rstest]
    fn test_apply_returns_error_when_negative_balance_and_borrowing_disabled() {
        let initial_event = AccountState::new(
            AccountId::from("SIM-001"),
            AccountType::Cash,
            vec![AccountBalance::new(
                Money::from("1000 USD"),
                Money::from("0 USD"),
                Money::from("1000 USD"),
            )],
            vec![],
            true,
            uuid4(),
            0.into(),
            0.into(),
            Some(Currency::USD()),
        );

        let mut account = CashAccount::new(initial_event, false, false);

        let negative_balance_event = AccountState::new(
            AccountId::from("SIM-001"),
            AccountType::Cash,
            vec![AccountBalance::new(
                Money::from("-500 USD"),
                Money::from("0 USD"),
                Money::from("-500 USD"),
            )],
            vec![],
            true,
            uuid4(),
            1.into(),
            1.into(),
            Some(Currency::USD()),
        );

        let result = account.apply(negative_balance_event);

        assert!(result.is_err());
        let err_msg = result.unwrap_err().to_string();
        assert!(err_msg.contains("negative"));
        assert!(err_msg.contains("borrowing not allowed"));
    }

    #[rstest]
    fn test_apply_succeeds_when_negative_balance_and_borrowing_enabled() {
        let initial_event = AccountState::new(
            AccountId::from("SIM-001"),
            AccountType::Cash,
            vec![AccountBalance::new(
                Money::from("1000 USD"),
                Money::from("0 USD"),
                Money::from("1000 USD"),
            )],
            vec![],
            true,
            uuid4(),
            0.into(),
            0.into(),
            Some(Currency::USD()),
        );

        let mut account = CashAccount::new(initial_event, false, true);

        let negative_balance_event = AccountState::new(
            AccountId::from("SIM-001"),
            AccountType::Cash,
            vec![AccountBalance::new(
                Money::from("-500 USD"),
                Money::from("0 USD"),
                Money::from("-500 USD"),
            )],
            vec![],
            true,
            uuid4(),
            1.into(),
            1.into(),
            Some(Currency::USD()),
        );

        let result = account.apply(negative_balance_event);

        assert!(result.is_ok());
        assert_eq!(
            account.balance_total(Some(Currency::USD())),
            Some(Money::from("-500 USD"))
        );
    }

    #[rstest]
    fn test_apply_clears_per_instrument_locks() {
        let initial_event = AccountState::new(
            AccountId::from("SIM-001"),
            AccountType::Cash,
            vec![AccountBalance::new(
                Money::from("10000 USD"),
                Money::from("0 USD"),
                Money::from("10000 USD"),
            )],
            vec![],
            true,
            uuid4(),
            0.into(),
            0.into(),
            Some(Currency::USD()),
        );

        let mut account = CashAccount::new(initial_event, false, false);
        let instrument_id = InstrumentId::from("AAPL.NASDAQ");

        // Set per-instrument lock
        account
            .update_balance_locked(instrument_id, Money::from("5000 USD"))
            .unwrap();
        assert_eq!(account.balances_locked.len(), 1);

        // Apply new state - should clear per-instrument locks
        let new_event = AccountState::new(
            AccountId::from("SIM-001"),
            AccountType::Cash,
            vec![AccountBalance::new(
                Money::from("8000 USD"),
                Money::from("0 USD"),
                Money::from("8000 USD"),
            )],
            vec![],
            true,
            uuid4(),
            1.into(),
            1.into(),
            Some(Currency::USD()),
        );

        account.apply(new_event).unwrap();

        assert!(account.balances_locked.is_empty());
        assert_eq!(
            account.balance_total(Some(Currency::USD())),
            Some(Money::from("8000 USD"))
        );
    }

    #[rstest]
    fn test_apply_empty_balances_preserves_per_instrument_locks() {
        let initial_event = AccountState::new(
            AccountId::from("SIM-001"),
            AccountType::Cash,
            vec![AccountBalance::new(
                Money::from("10000 USD"),
                Money::from("0 USD"),
                Money::from("10000 USD"),
            )],
            vec![],
            true,
            uuid4(),
            0.into(),
            0.into(),
            Some(Currency::USD()),
        );

        let mut account = CashAccount::new(initial_event, false, false);
        let instrument_id = InstrumentId::from("AAPL.NASDAQ");
        account
            .update_balance_locked(instrument_id, Money::from("5000 USD"))
            .unwrap();
        assert_eq!(account.balances_locked.len(), 1);

        let empty_event = AccountState::new(
            AccountId::from("SIM-001"),
            AccountType::Cash,
            vec![],
            vec![],
            true,
            uuid4(),
            1.into(),
            1.into(),
            Some(Currency::USD()),
        );

        account.apply(empty_event).unwrap();

        assert_eq!(account.balances_locked.len(), 1);
        assert_eq!(
            account.balance_total(Some(Currency::USD())),
            Some(Money::from("10000 USD"))
        );
        assert_eq!(account.event_count(), 2);
    }
}
