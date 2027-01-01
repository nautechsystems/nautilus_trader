// -------------------------------------------------------------------------------------------------
//  Copyright (C) 2015-2027 Nautech Systems Pty Ltd. All rights reserved.
//  https://nautechsystems.io
//
//  Licensed under the GNU Lesser General Public License Version 3.0 (the "License");
//  you may not use this file except in compliance with the License.
//  You may obtain a copy of the License at https://www.gnu.org/licenses/lgpl-3.0.en.html
//
//  Unless required by applicable law or agreed to in writing, software
//  distributed under the License is distributed on an "AS IS" BASIS,
//  WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
//  See the License for the specific language governing permissions and
//  limitations under the License.
// -------------------------------------------------------------------------------------------------

use ahash::AHashMap;
use indexmap::IndexMap;
use nautilus_core::UnixNanos;
use nautilus_model::{
    events::AccountState,
    types::{AccountBalance, Currency, MarginBalance},
};

#[derive(Debug, Default)]
pub(crate) struct PortfolioState {
    balances: AHashMap<Currency, BalanceObservation>,
    margins: IndexMap<Currency, MarginBalance>,
    margins_snapshot_ts_init: UnixNanos,
}

#[derive(Debug, Default)]
struct BalanceObservation {
    balance: Option<AccountBalance>,
    ts_init: UnixNanos,
}

impl PortfolioState {
    pub(crate) fn changed_update(
        &self,
        state: &AccountState,
    ) -> Option<(AccountBalance, Option<MarginBalance>)> {
        let [balance] = state.balances.as_slice() else {
            return None;
        };

        let currency = balance.currency;
        let previous = self.balances.get(&currency);
        if previous.is_some_and(|observed| state.ts_init < observed.ts_init) {
            return None;
        }

        // A snapshot replaces all margins, including those of omitted balance currencies
        let previous_margin = self.margins.get(&currency).copied();
        let margin = if state.ts_init < self.margins_snapshot_ts_init {
            previous_margin
        } else {
            state.margins.first().copied()
        };

        (previous.and_then(|observed| observed.balance) != Some(*balance)
            || previous_margin != margin)
            .then_some((*balance, margin))
    }

    pub(crate) fn record_update(
        &mut self,
        balance: AccountBalance,
        margin: Option<MarginBalance>,
        ts_init: UnixNanos,
    ) {
        let currency = balance.currency;
        self.balances.insert(
            currency,
            BalanceObservation {
                balance: Some(balance),
                ts_init,
            },
        );

        if let Some(margin) = margin {
            self.margins.insert(currency, margin);
        } else {
            self.margins.shift_remove(&currency);
        }
    }

    pub(crate) fn margins_with_update(
        &self,
        currency: Currency,
        margin: Option<MarginBalance>,
    ) -> Vec<MarginBalance> {
        self.margins
            .values()
            .filter(|entry| entry.currency != currency)
            .copied()
            .chain(margin)
            .collect()
    }

    pub(crate) fn record_snapshot(
        &mut self,
        balances: Vec<AccountBalance>,
        margins: Vec<MarginBalance>,
        ts_init: UnixNanos,
    ) {
        for balance in balances {
            let observed = self.balances.entry(balance.currency).or_default();
            observed.ts_init = ts_init;

            // The first stream observation still publishes after an HTTP snapshot
            if observed.balance.is_some() {
                observed.balance = Some(balance);
            }
        }

        self.margins = margins
            .into_iter()
            .map(|margin| (margin.currency, margin))
            .collect();
        self.margins_snapshot_ts_init = ts_init;
    }

    pub(crate) fn clear_observations(&mut self) {
        for observed in self.balances.values_mut() {
            observed.balance = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use nautilus_core::UUID4;
    use nautilus_model::{enums::AccountType, identifiers::AccountId, types::Money};
    use rstest::rstest;

    use super::*;

    #[rstest]
    fn snapshot_omission_retains_the_last_observed_balance() {
        let zero = Money::zero(Currency::BTC());
        let balance = AccountBalance::new(zero, zero, zero);

        let state = AccountState::new(
            AccountId::from("DERIBIT-001"),
            AccountType::Margin,
            vec![balance],
            vec![],
            true,
            UUID4::new(),
            UnixNanos::default(),
            UnixNanos::default(),
            None,
        );

        let mut portfolio = PortfolioState::default();
        portfolio.record_update(balance, None, UnixNanos::default());

        portfolio.record_snapshot(
            vec![AccountBalance::new(
                Money::from("15 ETH"),
                Money::from("3 ETH"),
                Money::from("12 ETH"),
            )],
            vec![MarginBalance::new(
                Money::from("3 ETH"),
                Money::from("1 ETH"),
                None,
            )],
            UnixNanos::default(),
        );

        assert_eq!(portfolio.changed_update(&state), None);
    }
}
