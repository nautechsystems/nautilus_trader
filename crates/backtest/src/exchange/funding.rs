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

//! Funding rate queueing, settlement, and valuation for [`SimulatedExchange`].

use nautilus_common::{
    cache::Cache,
    msgbus::{self, switchboard},
};
use nautilus_core::{DurationNanos, UUID4, UnixNanos};
use nautilus_model::{
    data::{Data, FundingRateUpdate},
    enums::{PositionAdjustmentType, PriceType},
    events::{FundingSettlement, PositionAdjusted, PositionEvent},
    identifiers::{InstrumentId, Venue},
    position::Position,
    types::{Currency, Money, Price},
};
use rust_decimal::Decimal;
use ustr::Ustr;

use super::SimulatedExchange;

impl SimulatedExchange {
    /// Processes a funding rate update.
    ///
    /// Returns the funding boundary timestamp when the engine should schedule a settlement.
    ///
    /// # Errors
    ///
    /// Returns an error if module pre-processing or funding settlement fails.
    pub fn process_funding_rate(
        &mut self,
        funding_rate: FundingRateUpdate,
    ) -> anyhow::Result<Option<UnixNanos>> {
        let replay_ts = self.clock.borrow().timestamp_ns();
        let instrument_id = funding_rate.instrument_id;
        let boundary = Self::funding_boundary(&funding_rate);
        let next_boundary = self.queue_funding_rate(funding_rate)?;

        if let Some(boundary) = boundary
            && boundary <= replay_ts
        {
            self.process_funding_settlement(instrument_id, boundary)?;
            return Ok(None);
        }

        Ok(next_boundary)
    }

    pub(crate) fn process_funding_rate_deferred(
        &mut self,
        funding_rate: FundingRateUpdate,
        replay_ts: UnixNanos,
    ) -> anyhow::Result<Option<UnixNanos>> {
        self.queue_funding_rate(funding_rate)?;
        Ok(self
            .next_funding_boundary()
            .filter(|boundary| *boundary > replay_ts))
    }

    fn queue_funding_rate(
        &mut self,
        funding_rate: FundingRateUpdate,
    ) -> anyhow::Result<Option<UnixNanos>> {
        self.pre_process_modules(|| Data::from(funding_rate))?;

        let Some(boundary) = Self::funding_boundary(&funding_rate) else {
            log::debug!(
                "Funding rate update for {} does not define a settlement boundary",
                funding_rate.instrument_id
            );
            return Ok(None);
        };

        let key = (boundary, funding_rate.instrument_id);
        if !self.funding_settlements.contains(&key) {
            self.pending_funding_rates.insert(key, funding_rate);
        }

        Ok(Some(boundary))
    }

    /// Processes a scheduled funding settlement for the instrument.
    ///
    /// # Errors
    ///
    /// Returns an error if a prior simulation module failure requires reset.
    pub fn process_funding_settlement(
        &mut self,
        instrument_id: InstrumentId,
        ts_event: UnixNanos,
    ) -> anyhow::Result<()> {
        self.check_callback_error()?;

        // A failed settlement logs its cause and leaves the funding rate pending
        self.settle_funding_boundary(ts_event, instrument_id);
        Ok(())
    }

    #[must_use]
    pub(crate) fn funding_boundaries_due(
        &self,
        replay_ts: UnixNanos,
    ) -> Vec<(UnixNanos, InstrumentId)> {
        self.pending_funding_rates
            .keys()
            .copied()
            .take_while(|(boundary, _)| *boundary <= replay_ts)
            .collect()
    }

    pub(crate) fn settle_funding_boundary(
        &mut self,
        boundary: UnixNanos,
        instrument_id: InstrumentId,
    ) -> bool {
        let key = (boundary, instrument_id);

        let Some(funding_rate) = self.pending_funding_rates.remove(&key) else {
            return true;
        };

        if self.settle_funding_rate(&funding_rate, boundary) {
            true
        } else {
            self.pending_funding_rates.insert(key, funding_rate);
            false
        }
    }

    #[must_use]
    pub(crate) fn next_funding_boundary(&self) -> Option<UnixNanos> {
        self.pending_funding_rates
            .first_key_value()
            .map(|((boundary, _), _)| *boundary)
    }

    fn settle_funding_rate(
        &mut self,
        funding_rate: &FundingRateUpdate,
        ts_event: UnixNanos,
    ) -> bool {
        let settlement_key = (ts_event, funding_rate.instrument_id);
        if self.funding_settlements.contains(&settlement_key) {
            return true;
        }

        let Some(exec_client) = &self.exec_client else {
            log::warn!(
                "Cannot settle funding for {}: execution client is not registered",
                funding_rate.instrument_id
            );
            return false;
        };

        let account_id = exec_client.account_id();
        let account_venue = exec_client.venue();

        if !self.prepare_funding_instrument(funding_rate.instrument_id) {
            return false;
        }

        // Snapshots without history: valuation reads only position state, and the snapshot is the
        // rollback point if settlement fails after the cached positions are adjusted in place
        let open_positions: Vec<Position> = {
            let cache = self.cache.borrow();
            cache
                .positions_open(
                    Some(&self.id),
                    Some(&funding_rate.instrument_id),
                    None,
                    Some(&account_id),
                    None,
                )
                .into_iter()
                .map(|position| position.clone_without_events())
                .collect()
        };

        if open_positions.is_empty() {
            self.funding_settlements.insert(settlement_key);
            return true;
        }

        let Some(settlement_price) = self.funding_settlement_price(funding_rate.instrument_id)
        else {
            log::warn!(
                "Cannot settle funding for {}: no mark price or top-of-book price",
                funding_rate.instrument_id
            );
            return false;
        };

        let settlement_currency = open_positions[0].settlement_currency;

        let Some(FundingValuation {
            positions: valued_positions,
            account_adjustment,
        }) = value_funding_positions(
            funding_rate,
            settlement_price,
            open_positions,
            settlement_currency,
        )
        else {
            return false;
        };

        let Some(account_adjustment) = self.prepare_funding_account_adjustment(
            funding_rate.instrument_id,
            account_venue,
            account_adjustment,
        ) else {
            return false;
        };

        let ts_init = self.clock.borrow().timestamp_ns();

        let settlement = FundingSettlement::new(
            msgbus::get_message_bus().borrow().trader_id,
            funding_rate.instrument_id,
            account_id,
            funding_rate.rate,
            settlement_price,
            settlement_currency,
            UUID4::new(),
            ts_event,
            ts_init,
        );

        let mut adjusted_positions = Vec::with_capacity(valued_positions.len());

        for (original, pnl_change) in valued_positions {
            let adjustment = PositionAdjusted::new(
                settlement.trader_id,
                original.strategy_id,
                original.instrument_id,
                original.id,
                original.account_id,
                PositionAdjustmentType::Funding,
                None,
                Some(pnl_change),
                Some(Ustr::from(&format!(
                    "funding_settlement:{}",
                    settlement.event_id
                ))),
                UUID4::new(),
                settlement.ts_event,
                settlement.ts_init,
            );

            adjusted_positions.push((original, adjustment));
        }

        if !self.apply_funding_adjustments(&adjusted_positions, account_adjustment) {
            return false;
        }

        self.funding_settlements.insert(settlement_key);
        let settlement_topic = switchboard::get_funding_settlement_topic(settlement.instrument_id);
        msgbus::publish_any(settlement_topic, &settlement);

        for (_, adjustment) in adjusted_positions {
            let strategy_id = adjustment.strategy_id;
            let event = PositionEvent::PositionAdjusted(adjustment);
            let topic = switchboard::get_event_position_topic(strategy_id);
            msgbus::publish_position_event(topic, &event);
        }

        true
    }

    fn prepare_funding_instrument(&mut self, instrument_id: InstrumentId) -> bool {
        match self.ensure_matching_engine(instrument_id) {
            Ok(true) => true,
            Ok(false) => {
                log::warn!(
                    "Cannot settle funding for {instrument_id}: no matching engine or instrument"
                );
                false
            }
            Err(e) => {
                log::error!(
                    "Cannot settle funding for {instrument_id}: failed to add instrument: {e}"
                );
                false
            }
        }
    }

    fn prepare_funding_account_adjustment(
        &self,
        instrument_id: InstrumentId,
        account_venue: Venue,
        adjustment: Money,
    ) -> Option<Money> {
        if self.frozen_account {
            return Some(adjustment);
        }

        let cache = self.cache.borrow();

        let Some(account) = cache.account_for_venue(&account_venue) else {
            log::error!("Cannot settle funding: no account for venue {account_venue}");
            return None;
        };

        // A single-currency account holds only its base currency, so the cash
        // adjustment is converted there; position PnL keeps the settlement currency
        let adjustment = match account.base_currency() {
            Some(base_currency) if adjustment.currency != base_currency => {
                convert_funding_adjustment(
                    &cache,
                    instrument_id,
                    account_venue,
                    base_currency,
                    adjustment,
                )?
            }
            _ => adjustment,
        };

        let Some(balance) = account.balance(Some(adjustment.currency)) else {
            log::error!(
                "Cannot settle funding: no account balance for currency {}",
                adjustment.currency
            );
            return None;
        };

        if balance.total.checked_add(adjustment).is_none()
            || balance.free.checked_add(adjustment).is_none()
        {
            log::error!(
                "Cannot settle funding: {} account adjustment exceeds Money bounds",
                adjustment.currency
            );
            return None;
        }

        Some(adjustment)
    }

    fn apply_funding_adjustments(
        &self,
        adjusted_positions: &[(Position, PositionAdjusted)],
        account_adjustment: Money,
    ) -> bool {
        {
            let mut cache = self.cache.borrow_mut();
            for (index, (original, adjustment)) in adjusted_positions.iter().enumerate() {
                if let Err(e) = cache.update_position_from_adjustment(original.id, *adjustment) {
                    log::error!(
                        "Cannot update position {} after funding settlement: {e}",
                        original.id
                    );

                    // Include the failing position in case its adjustment was applied before
                    // a backing integrity check rejected it.
                    revert_funding_adjustments(
                        &mut cache,
                        &adjusted_positions[..=index],
                        "funding settlement",
                    );
                    return false;
                }
            }
        }

        if !self.adjust_account_balance(account_adjustment, true) {
            let mut cache = self.cache.borrow_mut();
            revert_funding_adjustments(&mut cache, adjusted_positions, "account adjustment");
            return false;
        }

        true
    }

    fn funding_settlement_price(&self, instrument_id: InstrumentId) -> Option<Price> {
        if let Some(mark_price) = self.cache.borrow().mark_price(&instrument_id) {
            return Some(mark_price.value);
        }

        let bid = self.best_bid_price(instrument_id)?;
        let ask = self.best_ask_price(instrument_id)?;
        let midpoint = (bid.as_decimal() + ask.as_decimal()) / Decimal::from(2);
        Price::from_decimal_dp(midpoint, bid.precision.max(ask.precision)).ok()
    }

    fn is_interval_funding_boundary(funding_rate: &FundingRateUpdate) -> bool {
        let Some(interval_mins) = funding_rate.interval else {
            return false;
        };

        let Ok(interval) = DurationNanos::try_from_mins(u64::from(interval_mins)) else {
            return false;
        };

        !interval.is_zero() && funding_rate.ts_event.floor(interval) == funding_rate.ts_event
    }

    fn funding_boundary(funding_rate: &FundingRateUpdate) -> Option<UnixNanos> {
        funding_rate.next_funding_ns.or_else(|| {
            Self::is_interval_funding_boundary(funding_rate).then_some(funding_rate.ts_event)
        })
    }
}

struct FundingValuation {
    positions: Vec<(Position, Money)>,
    account_adjustment: Money,
}

fn value_funding_positions(
    funding_rate: &FundingRateUpdate,
    settlement_price: Price,
    open_positions: Vec<Position>,
    settlement_currency: Currency,
) -> Option<FundingValuation> {
    let mut valued_positions = Vec::with_capacity(open_positions.len());
    let mut account_adjustment: Option<Money> = None;

    for position in open_positions {
        let pnl_change = value_funding_position(
            funding_rate,
            settlement_price,
            &position,
            settlement_currency,
        )?;

        // Seed from the first amount, whose raw scale can differ from the settlement currency
        let total = match account_adjustment {
            Some(current) => current.checked_add(pnl_change),
            None => Some(pnl_change),
        };

        let Some(total) = total else {
            log::error!(
                "Cannot settle funding for {}: aggregate account adjustment overflow",
                funding_rate.instrument_id
            );
            return None;
        };

        account_adjustment = Some(total);
        valued_positions.push((position, pnl_change));
    }

    Some(FundingValuation {
        positions: valued_positions,
        account_adjustment: account_adjustment?,
    })
}

fn value_funding_position(
    funding_rate: &FundingRateUpdate,
    settlement_price: Price,
    position: &Position,
    settlement_currency: Currency,
) -> Option<Money> {
    if position.settlement_currency != settlement_currency {
        log::error!(
            "Cannot settle funding for {}: position settlement currencies differ",
            funding_rate.instrument_id
        );
        return None;
    }

    let notional = match position.try_notional_value(settlement_price) {
        Ok(notional) => notional,
        Err(e) => {
            log::error!(
                "Cannot settle funding for position {}: invalid notional value: {e}",
                position.id
            );
            return None;
        }
    };

    let side = if position.signed_qty > Decimal::ZERO {
        -Decimal::ONE
    } else {
        Decimal::ONE
    };

    let Some(amount) = notional
        .as_decimal()
        .checked_mul(funding_rate.rate)
        .and_then(|value| value.checked_mul(side))
    else {
        log::error!(
            "Cannot settle funding for position {}: funding amount overflow",
            position.id
        );
        return None;
    };

    let pnl_change = match Money::from_decimal(amount, notional.currency) {
        Ok(money) => money,
        Err(e) => {
            log::error!(
                "Cannot settle funding for position {}: invalid funding amount: {e}",
                position.id
            );
            return None;
        }
    };

    if pnl_change.currency != settlement_currency {
        log::error!(
            "Cannot settle funding for position {}: settlement currency {} differs from funding currency {}",
            position.id,
            settlement_currency,
            pnl_change.currency
        );
        return None;
    }

    if let Some(realized) = position.realized_pnl {
        if realized.currency != pnl_change.currency {
            log::error!(
                "Cannot settle funding for position {}: realized PnL currency {} differs from funding currency {}",
                position.id,
                realized.currency,
                pnl_change.currency
            );
            return None;
        }

        if realized.checked_add(pnl_change).is_none() {
            log::error!(
                "Cannot settle funding for position {}: realized PnL overflow",
                position.id
            );
            return None;
        }
    }

    Some(pnl_change)
}

fn convert_funding_adjustment(
    cache: &Cache,
    instrument_id: InstrumentId,
    account_venue: Venue,
    base_currency: Currency,
    adjustment: Money,
) -> Option<Money> {
    let xrate = match cache.try_get_xrate(
        account_venue,
        adjustment.currency,
        base_currency,
        PriceType::Mid,
    ) {
        Ok(Some(xrate)) => xrate,
        Ok(None) => {
            log::warn!(
                "Cannot settle funding for {}: no exchange rate from {} to {base_currency}",
                instrument_id,
                adjustment.currency
            );
            return None;
        }
        Err(e) => {
            log::warn!(
                "Cannot settle funding for {}: exchange rate from {} to {base_currency}: {e}",
                instrument_id,
                adjustment.currency
            );
            return None;
        }
    };

    let Some(amount) = adjustment.as_decimal().checked_mul(xrate) else {
        log::error!("Cannot settle funding for {instrument_id}: currency conversion overflow");
        return None;
    };

    let converted = match Money::from_decimal(amount, base_currency) {
        Ok(money) => money,
        Err(e) => {
            log::error!(
                "Cannot settle funding for {instrument_id}: invalid converted adjustment: {e}"
            );
            return None;
        }
    };

    Some(converted)
}

// Reverts funding adjustments applied in place, newest first, restoring and persisting each
// position from the snapshot taken before settlement
fn revert_funding_adjustments(
    cache: &mut Cache,
    adjusted: &[(Position, PositionAdjusted)],
    failed_step: &str,
) {
    for (original, _) in adjusted.iter().rev() {
        if let Err(e) = cache.revert_position_adjustment(original) {
            log::error!(
                "Cannot roll back position {} after failed {failed_step}: {e}",
                original.id
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, rc::Rc};

    use nautilus_model::{
        data::FundingRateUpdate,
        enums::{OmsType, OrderSide, PositionAdjustmentType},
        events::PositionAdjusted,
        identifiers::{AccountId, TraderId},
        instruments::{Instrument, InstrumentAny, stubs::audusd_sim},
        stubs::TestDefault,
        types::{Currency, Money, Price, money::MONEY_RAW_MAX},
    };
    #[cfg(feature = "defi")]
    use nautilus_model::{
        enums::CurrencyType,
        instruments::{CryptoPerpetual, stubs::btcusd_inverse_perp},
    };
    use rstest::rstest;
    use rust_decimal::Decimal;
    use rust_decimal_macros::dec;

    use super::*;
    use crate::{
        exchange::tests::{Dispatch, liquidation_position, setup_exchange},
        execution_client::BacktestExecutionClient,
    };

    #[cfg(feature = "defi")]
    #[rstest]
    fn test_funding_valuation_accepts_settlement_currency_with_other_raw_scale(
        btcusd_inverse_perp: CryptoPerpetual,
    ) {
        let instrument = InstrumentAny::CryptoPerpetual(btcusd_inverse_perp);
        let mut position = liquidation_position(&instrument, OrderSide::Buy);
        let settlement_currency = Currency::new("BTC", 18, 0, "Bitcoin", CurrencyType::Crypto);
        position.settlement_currency = settlement_currency;
        position.realized_pnl = None;

        let funding_rate = FundingRateUpdate::new(
            instrument.id(),
            dec!(0.01),
            Some(480),
            None,
            UnixNanos::from(2),
            UnixNanos::from(3),
        );

        let valuation = value_funding_positions(
            &funding_rate,
            Price::from("100.0"),
            vec![position],
            settlement_currency,
        )
        .unwrap();

        let adjustment = valuation.account_adjustment;
        assert_eq!(adjustment.as_decimal(), dec!(-0.0001));
        assert_eq!(adjustment.currency.precision, 8);
    }

    #[rstest]
    #[case::position_failure(false)]
    #[case::account_failure(true)]
    fn test_funding_application_rolls_back_positions(#[case] account_failure: bool) {
        let instrument = InstrumentAny::CurrencyPair(audusd_sim());
        let exchange = Rc::new(RefCell::new(setup_exchange(Dispatch::Queued)));
        let cache = exchange.borrow().cache.clone();
        let clock = exchange.borrow().clock.clone();

        let client = BacktestExecutionClient::new(
            TraderId::test_default(),
            AccountId::test_default(),
            &exchange,
            cache.clone(),
            clock,
            None,
        );

        exchange.borrow_mut().register_client(Rc::new(client));
        let mut adjusted_positions = Vec::new();

        for (index, id) in ["P-FUND-A", "P-FUND-B"].into_iter().enumerate() {
            let mut original = liquidation_position(&instrument, OrderSide::Buy);
            original.id = id.into();
            cache
                .borrow_mut()
                .add_position(&original, OmsType::Hedging)
                .unwrap();

            let currency = if index == 1 && !account_failure {
                Currency::AUD()
            } else {
                Currency::USD()
            };

            let pnl_change = Money::from_decimal(dec!(-3.25), currency).unwrap();

            let adjustment = PositionAdjusted::new(
                original.trader_id,
                original.strategy_id,
                original.instrument_id,
                original.id,
                original.account_id,
                PositionAdjustmentType::Funding,
                None,
                Some(pnl_change),
                None,
                UUID4::new(),
                UnixNanos::from(2),
                UnixNanos::from(3),
            );

            adjusted_positions.push((original, adjustment));
        }

        let applied = exchange
            .borrow()
            .apply_funding_adjustments(&adjusted_positions, Money::from("-6.50 USD"));

        assert!(!applied);

        for (original, _) in adjusted_positions {
            let actual = cache.borrow().position_owned(&original.id).unwrap();
            assert_eq!(
                serde_json::to_value(&actual).unwrap(),
                serde_json::to_value(&original).unwrap()
            );
        }
    }

    #[rstest]
    #[case::decimal_overflow(Decimal::MAX)]
    #[case::money_bounds(Money::from_raw(MONEY_RAW_MAX, Currency::USD()).as_decimal())]
    fn test_funding_valuation_rejects_overflow(#[case] rate: Decimal) {
        let instrument = InstrumentAny::CurrencyPair(audusd_sim());
        let position = liquidation_position(&instrument, OrderSide::Buy);

        let funding_rate = FundingRateUpdate::new(
            instrument.id(),
            rate,
            Some(480),
            None,
            UnixNanos::from(2),
            UnixNanos::from(3),
        );

        let valued = value_funding_position(
            &funding_rate,
            Price::from("100.00000"),
            &position,
            Currency::USD(),
        );
        assert_eq!(valued, None);
    }
}
