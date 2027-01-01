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

//! Physical option exercise and futures-style option variation clearing for [`SimulatedExchange`].

use ahash::{AHashMap, AHashSet};
use nautilus_common::{
    cache::Cache,
    msgbus::{self, MessagingSwitchboard},
};
use nautilus_core::UnixNanos;
use nautilus_model::{
    accounts::{AccountAny, margin::OptionVariation},
    data::InstrumentClose,
    enums::{AccountType, InstrumentCloseType, OptionPremiumStyle, SettlementType},
    events::AccountState,
    identifiers::AccountId,
    instruments::{Instrument, InstrumentAny},
    types::Price,
};
use rust_decimal::Decimal;

use super::SimulatedExchange;

impl SimulatedExchange {
    pub(super) fn validate_option_instrument(
        &self,
        instrument: &InstrumentAny,
    ) -> anyhow::Result<()> {
        if self
            .futures_settlement_option_ids
            .contains(&instrument.id())
        {
            let underlying = match instrument {
                InstrumentAny::OptionContract(option)
                    if option.settlement_type == Some(SettlementType::Physical) =>
                {
                    option.underlying_instrument_id
                }
                InstrumentAny::CryptoOption(option)
                    if option.settlement_type == Some(SettlementType::Physical) =>
                {
                    option.underlying_instrument_id
                }
                _ => None,
            };
            let Some(id) = underlying else {
                anyhow::bail!(
                    "Futures settlement requires a physical option with an underlying: {}",
                    instrument.id()
                );
            };

            if let Some(underlying) = self.cache.borrow().instrument(&id) {
                anyhow::ensure!(
                    matches!(underlying, InstrumentAny::FuturesContract(_)),
                    "Expected a futures contract for option {}, was {id}",
                    instrument.id()
                );
            }
        }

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

    pub(crate) fn process_futures_close(&mut self, close: InstrumentClose) -> anyhow::Result<()> {
        if self.futures_settlement_option_ids.is_empty() {
            return Ok(());
        }

        let id = close.instrument_id;

        if !matches!(
            self.cache.borrow().instrument(&id),
            Some(InstrumentAny::FuturesContract(_))
        ) || !self
            .futures_settlement_option_ids
            .iter()
            .filter_map(|option_id| self.matching_engines.get(option_id))
            .any(|engine| {
                engine
                    .futures_exercise_key()
                    .is_some_and(|(future, _)| future == id)
            })
        {
            return Ok(());
        }

        let mut cache = self.cache.borrow_mut();

        let expired = cache.instrument_expiry_close(&id).is_some();

        if close.close_type == InstrumentCloseType::ContractExpired {
            if !expired {
                cache.cache_instrument_close(close);
            }
            return Ok(());
        }

        if close.close_type != InstrumentCloseType::Settlement {
            return Ok(());
        }

        if close.ts_event > close.ts_init || close.close_price.is_sentinel() {
            log::warn!("Ignoring invalid futures settlement {close}");
            return Ok(());
        }

        // A later expiry notice can select a backfill older than the latest cached report.
        // Keep the terminal close intact so a settlement cannot reopen delivery.
        let key = (id, close.ts_event);
        let latest = cache.instrument_close(&id);

        if let Some(prior) = self.exercise_settlements.get(&key).or(latest)
            && prior.close_type == InstrumentCloseType::Settlement
            && prior.ts_event == close.ts_event
        {
            anyhow::ensure!(
                prior.close_price == close.close_price,
                "Conflicting futures settlement prices for {id} at {}",
                close.ts_event
            );
        } else if !expired && latest.is_none_or(|prior| prior.ts_event <= close.ts_event) {
            cache.cache_instrument_close(close);
        }

        self.exercise_settlements.insert(key, close);
        self.exercise_retry_due = true;
        Ok(())
    }

    // Resolve each option against its effective expiry, including delayed expiry notices.
    // A same-timestamp expiry of the underlying must be visible before physical delivery.
    pub(crate) fn retry_option_exercises(&mut self, ts_now: UnixNanos) {
        if !self.exercise_retry_due {
            return;
        }
        self.exercise_retry_due = false;

        for id in &self.futures_settlement_option_ids {
            if let Some(engine) = self.matching_engines.get_mut(id)
                && !engine.is_expiration_processed()
                && let Some(key) = engine.futures_exercise_key()
                && let Some(mark) = self.exercise_settlements.get(&key)
                && mark.ts_init <= ts_now
            {
                engine.process_futures_option_expiration(ts_now, *mark);
            }
        }
    }

    pub(super) fn prune_exercise_settlements(&mut self, ts_now: UnixNanos) {
        if self.exercise_settlements.is_empty() {
            return;
        }
        let active: AHashSet<_> = self
            .futures_settlement_option_ids
            .iter()
            .filter_map(|id| self.matching_engines.get(id))
            .filter(|engine| !engine.is_expiration_processed())
            .filter_map(|engine| engine.futures_exercise_key().map(|(id, _)| id))
            .collect();
        self.exercise_settlements
            .retain(|(id, _), mark| mark.ts_init >= ts_now || active.contains(id));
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
