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

//! Futures-style option variation clearing for [`SimulatedExchange`].

use ahash::AHashMap;
use nautilus_common::{
    cache::Cache,
    msgbus::{self, MessagingSwitchboard},
};
use nautilus_core::UnixNanos;
use nautilus_model::{
    accounts::{AccountAny, margin::OptionVariation},
    data::InstrumentClose,
    enums::{AccountType, InstrumentCloseType, OptionPremiumStyle},
    events::AccountState,
    identifiers::AccountId,
    instruments::{Instrument, InstrumentAny},
    types::Price,
};
use rust_decimal::Decimal;

use super::SimulatedExchange;

impl SimulatedExchange {
    pub(super) fn validate_option_variation_instrument(
        &self,
        instrument: &InstrumentAny,
    ) -> anyhow::Result<()> {
        if is_futures_style(instrument) {
            let instrument_id = instrument.id();
            let currency = instrument.settlement_currency();
            anyhow::ensure!(
                self.account_type == AccountType::Margin,
                "Futures-style option {instrument_id} requires a margin account"
            );
            anyhow::ensure!(
                instrument.quote_currency() == currency && instrument.cost_currency() == currency,
                "An explicit conversion is required to clear futures-style option {instrument_id} in {currency}"
            );
            anyhow::ensure!(
                self.starting_balances
                    .iter()
                    .any(|balance| balance.currency == currency),
                "Futures-style option {instrument_id} requires an account balance in {currency}"
            );
        }

        Ok(())
    }

    pub(crate) fn option_variation_due(&self, ts_now: UnixNanos) -> bool {
        self.option_variation_expirations
            .first()
            .is_some_and(|(expiration, _)| *expiration <= ts_now)
    }

    pub(crate) fn settle_expired_option_variations(
        &mut self,
        ts_now: UnixNanos,
    ) -> anyhow::Result<()> {
        if !self.option_variation_due(ts_now) {
            return Ok(());
        }

        let expired: Vec<_> = self
            .option_variation_expirations
            .iter()
            .copied()
            .take_while(|(expiration, _)| *expiration <= ts_now)
            .filter(|(_, id)| self.matching_engines[id].is_expiration_processed())
            .collect();

        for (expiration, instrument_id) in expired {
            let option = &self.instruments[&instrument_id];
            let price = Price::zero(option.price_precision());

            let close = InstrumentClose::new(
                instrument_id,
                price,
                InstrumentCloseType::ContractExpired,
                ts_now,
                ts_now,
            );

            self.settle_option_variation(close)?;
            self.option_variation_expirations
                .remove(&(expiration, instrument_id));
        }

        Ok(())
    }

    pub(super) fn settle_option_variation(&self, close: InstrumentClose) -> anyhow::Result<()> {
        let instrument_id = close.instrument_id;
        let instrument = &self.instruments[&instrument_id];

        let client = self.exec_client.as_ref().ok_or_else(|| {
            anyhow::anyhow!("No execution client for option clearing of {instrument_id}")
        })?;

        let account_id = client.account_id();

        let states = {
            let mut cache = self.cache.borrow_mut();
            let accounts = prepare_option_clearing(&cache, account_id, instrument, close)?;
            let mut states = Vec::new();

            for (account, state) in accounts {
                if let Some(state) = state {
                    cache.update_account_owned(account)?;
                    states.push(state);
                } else {
                    cache.cache_account_owned(account);
                }
            }

            states
        };

        let endpoint = MessagingSwitchboard::portfolio_update_account();
        for state in states {
            msgbus::send_account_state(endpoint, &state);
        }

        Ok(())
    }
}

pub(super) fn is_futures_style(instrument: &InstrumentAny) -> bool {
    instrument.premium_style() == Some(OptionPremiumStyle::FuturesStyle)
}

pub(super) fn option_variation_expiration(instrument: &InstrumentAny) -> Option<UnixNanos> {
    if !is_futures_style(instrument) {
        return None;
    }

    instrument.expiration_ns().filter(|ts| !ts.is_zero())
}

fn prepare_option_clearing(
    cache: &Cache,
    listing_account_id: AccountId,
    instrument: &InstrumentAny,
    close: InstrumentClose,
) -> anyhow::Result<Vec<(AccountAny, Option<AccountState>)>> {
    let listing_account = cache.account_ref(&listing_account_id);

    let Some(AccountAny::Margin(listing_account)) = listing_account.as_deref() else {
        anyhow::bail!("No margin account {listing_account_id} for option clearing");
    };

    // The listing account sees every cycle, including marks before another account receives delivery
    if listing_account.option_settlement_is_duplicate(close)? {
        return Ok(Vec::new());
    }

    let mut quantities = option_clearing_quantities(cache, close)?;
    let mut accounts: Vec<_> = cache.accounts_all_refs().collect();
    accounts.sort_unstable_by_key(|account| account.id());
    let mut prepared = Vec::new();

    for account in accounts {
        let account_id = account.id();
        let quantity = quantities.remove(&account_id);

        let AccountAny::Margin(margin) = &*account else {
            anyhow::ensure!(
                quantity.is_none(),
                "Account {account_id} cannot clear options"
            );
            continue;
        };

        let recorded = margin
            .option_variation(&close.instrument_id)
            .map(OptionVariation::quantity);
        let quantity = quantity.filter(|_| margin.calculate_account_state);
        if account_id != listing_account_id && recorded.is_none() && quantity.is_none() {
            continue;
        }

        anyhow::ensure!(
            quantity.unwrap_or_default() == recorded.unwrap_or_default(),
            "Option clearing quantity mismatch for {} in account {account_id}: ledger {recorded:?}, positions {quantity:?}",
            close.instrument_id
        );
        let mut margin = margin.clone();
        let state = margin.settle_option_variation(instrument, close)?;
        prepared.push((AccountAny::Margin(margin), state));
    }

    anyhow::ensure!(
        quantities.is_empty(),
        "Missing position owner for option clearing of {}",
        close.instrument_id
    );
    Ok(prepared)
}

fn option_clearing_quantities(
    cache: &Cache,
    close: InstrumentClose,
) -> anyhow::Result<AHashMap<AccountId, Decimal>> {
    let instrument_id = close.instrument_id;
    let positions = cache.positions_open(None, Some(&instrument_id), None, None, None);
    anyhow::ensure!(
        close.close_type != InstrumentCloseType::ContractExpired || positions.is_empty(),
        "Cannot clear final option variation for {instrument_id} before all expiry fills apply"
    );

    let mut quantities = AHashMap::<_, Decimal>::new();
    for position in positions {
        let quantity = quantities.entry(position.account_id).or_default();
        *quantity = quantity.checked_add(position.signed_qty).ok_or_else(|| {
            anyhow::anyhow!("Option position quantity overflow for {instrument_id}")
        })?;
    }

    Ok(quantities)
}
