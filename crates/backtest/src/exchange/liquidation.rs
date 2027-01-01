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

//! Maintenance margin checks and liquidation execution for [`SimulatedExchange`].

use std::cmp::Reverse;

use ahash::AHashMap;
use nautilus_common::cache::Cache;
use nautilus_core::UnixNanos;
use nautilus_model::{
    accounts::{Account, AccountAny, MarginAccount},
    data::BarType,
    enums::{AggregationSource, PositionSide, PriceType},
    identifiers::{AccountId, InstrumentId},
    instruments::Instrument,
    position::Position,
    types::{
        Currency, Money, Price,
        fixed::{check_float_precision, fixed_i128_to_f64},
    },
};
use ruint::aliases::U256;
use rust_decimal::Decimal;

use super::{SimulatedExchange, options::is_futures_style};

impl SimulatedExchange {
    /// Checks if any margin accounts have breached maintenance margin and liquidates open
    /// positions when the trigger threshold is met.
    ///
    /// Liquidation is scoped to the breached settlement currency: only positions whose
    /// instrument settles in the same currency as the breached margin account are closed.
    /// Positions settled in other currencies remain open, isolating the liquidation to
    /// the currency whose equity fell below the maintenance threshold.
    ///
    /// > **Note**: A future `cross_margin_mode` venue configuration could extend this to
    /// > liquidate all positions across all settlement currencies simultaneously.
    ///
    /// # Errors
    ///
    /// Returns an error if a balance, maintenance margin, or PnL exceeds the supported
    /// precision or if the fixed-point equity calculation overflows.
    /// The check runs before sending liquidation orders.
    pub fn process_liquidations(&mut self, ts_now: UnixNanos) -> anyhow::Result<()> {
        if let Some(plan) = self.plan_liquidations()? {
            self.execute_liquidations(plan, ts_now);
        }

        Ok(())
    }

    #[allow(
        clippy::useless_conversion,
        reason = "i128::from widens MoneyRaw in standard-precision builds"
    )]
    pub(crate) fn plan_liquidations(&self) -> anyhow::Result<Option<LiquidationPlan>> {
        let Some(ratio) = &self.liquidation_trigger_ratio else {
            return Ok(None);
        };

        if self.frozen_account {
            return Ok(None);
        }

        let cache = self.cache.borrow();

        let Some(account) = cache.account_for_venue(&self.id) else {
            return Ok(None);
        };

        let AccountAny::Margin(margin_account) = &*account else {
            return Ok(None);
        };

        let account_id = margin_account.id();
        let open_positions = cache.positions_open_refs(None, None, None, Some(&account_id), None);
        if open_positions.is_empty() {
            return Ok(Some(LiquidationPlan {
                account_id,
                ratio: ratio.value,
                triggers: Vec::new(),
            }));
        }

        let currencies: Vec<Currency> = margin_account.currencies();

        // Pre-bucket positions by settlement currency to avoid repeated full scans
        let mut positions_by_currency: AHashMap<Currency, Vec<&Position>> = AHashMap::new();
        for position in &open_positions {
            positions_by_currency
                .entry(position.settlement_currency)
                .or_default()
                .push(position);
        }

        let mut triggers = Vec::new();

        for currency in currencies {
            let Some(positions) = positions_by_currency.get(&currency) else {
                continue;
            };

            let Some(balance) = margin_account.balance(Some(currency)) else {
                continue;
            };

            // The precision checks keep balance, PnL, and margin on the same raw scale
            check_float_precision(currency.precision.max(balance.total.currency.precision))
                .map_err(|e| {
                    anyhow::anyhow!(
                        "Cannot check liquidation balance for {account_id} ({currency}): {e}"
                    )
                })?;

            let adjustment =
                liquidation_equity_adjustment(&cache, margin_account, currency, positions)?;

            let Some(adjustment) = adjustment else {
                continue; // defer until all positions are priced
            };

            let equity = i128::from(balance.total.raw()).checked_add(adjustment).ok_or_else(|| {
                anyhow::anyhow!("Cannot calculate liquidation equity for {account_id} ({currency}): overflow")
            })?;

            for margin in margin_account.margins_in(currency) {
                check_float_precision(margin.maintenance.currency.precision).map_err(|e| {
                    let margin_source = margin.instrument_id.map_or_else(
                        || account_id.to_string(),
                        |id| id.to_string(),
                    );
                    anyhow::anyhow!(
                        "Cannot check liquidation maintenance margin for {margin_source} ({currency}): {e}"
                    )
                })?;
            }

            let maintenance = i128::from(margin_account.total_maintenance_margin(currency).raw());
            if maintenance == 0 || !ratio.breached(equity, maintenance) {
                continue;
            }

            triggers.push(LiquidationTrigger {
                currency,
                equity,
                maintenance,
            });
        }

        Ok(Some(LiquidationPlan {
            account_id,
            ratio: ratio.value,
            triggers,
        }))
    }

    pub(crate) fn execute_liquidations(&mut self, plan: LiquidationPlan, ts_now: UnixNanos) {
        for trigger in plan.triggers {
            log::warn!(
                "LIQUIDATION triggered for account {} currency {}: equity={:.4}, maintenance={:.4}, ratio={}",
                plan.account_id,
                trigger.currency,
                fixed_i128_to_f64(trigger.equity),
                fixed_i128_to_f64(trigger.maintenance),
                plan.ratio,
            );

            for matching_engine in self.matching_engines.values_mut() {
                matching_engine.liquidate_open_positions(
                    ts_now,
                    self.liquidation_cancel_open_orders,
                    trigger.currency,
                );
            }
        }

        self.drain_oto_commands();
    }
}

pub(crate) struct LiquidationPlan {
    account_id: AccountId,
    ratio: f64,
    triggers: Vec<LiquidationTrigger>,
}

struct LiquidationTrigger {
    currency: Currency,
    equity: i128,
    maintenance: i128,
}

pub(super) struct LiquidationRatio {
    value: f64,
    numerator: U256,
    denominator: U256,
}

impl LiquidationRatio {
    pub(super) fn new(value: f64) -> anyhow::Result<Self> {
        anyhow::ensure!(
            value.is_finite() && value > 0.0,
            "Liquidation trigger ratio must be positive and finite, was {value}"
        );

        let scientific = format!("{value:e}");
        let (significand, exponent) = scientific
            .split_once('e')
            .ok_or_else(|| anyhow::anyhow!("Invalid scientific notation for ratio {value}"))?;
        let significand = significand.parse::<Decimal>()?;
        let exponent = exponent.parse::<i32>()? - i32::try_from(significand.scale())?;
        let mantissa = U256::from(significand.mantissa().unsigned_abs());
        let power = U256::from(10_u8).saturating_pow(U256::from(exponent.unsigned_abs()));
        let (numerator, denominator) = if exponent < 0 {
            (mantissa, power)
        } else {
            (mantissa.saturating_mul(power), U256::ONE)
        };

        Ok(Self {
            value,
            numerator,
            denominator,
        })
    }

    fn breached(&self, equity: i128, maintenance: i128) -> bool {
        if equity.signum() != maintenance.signum() {
            return equity < maintenance;
        }

        // Only one side can saturate. The unscaled side fits in 128 bits plus
        // the at most 17 decimal digits of the ratio significand.
        let equity_magnitude = U256::from(equity.unsigned_abs()).saturating_mul(self.denominator);
        let threshold = U256::from(maintenance.unsigned_abs()).saturating_mul(self.numerator);
        if equity < 0 {
            equity_magnitude >= threshold
        } else {
            equity_magnitude <= threshold
        }
    }
}

#[allow(
    clippy::useless_conversion,
    reason = "i128::from widens MoneyRaw in standard-precision builds"
)]
fn liquidation_equity_adjustment(
    cache: &Cache,
    account: &MarginAccount,
    currency: Currency,
    positions: &[&Position],
) -> anyhow::Result<Option<i128>> {
    let mut adjustment = 0_i128;
    let mut bar_types = None;
    let mut option_positions = AHashMap::<_, Vec<&Position>>::new();

    for &position in positions {
        if cache
            .instrument(&position.instrument_id)
            .is_some_and(is_futures_style)
        {
            if position.account_id == account.id() {
                option_positions
                    .entry(position.instrument_id)
                    .or_default()
                    .push(position);
            }

            continue;
        }

        let Some(value) = liquidation_position_value(
            cache,
            position,
            account.calculate_account_state,
            &mut bar_types,
        ) else {
            return Ok(None);
        };

        check_float_precision(value.currency.precision).map_err(|e| {
            anyhow::anyhow!(
                "Cannot check liquidation value for {} ({}, {}): {e}",
                position.id,
                position.instrument_id,
                value.currency
            )
        })?;

        adjustment = adjustment
            .checked_add(i128::from(value.raw()))
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Cannot sum liquidation position values for {}: overflow",
                    position.id
                )
            })?;
    }

    let Some(option_variation) =
        liquidation_option_variation(cache, account, currency, &option_positions, &mut bar_types)?
    else {
        return Ok(None);
    };

    let adjustment = adjustment.checked_add(option_variation).ok_or_else(|| {
        anyhow::anyhow!(
            "Cannot sum liquidation equity adjustments for {}: overflow",
            account.id()
        )
    })?;

    Ok(Some(adjustment))
}

#[allow(
    clippy::useless_conversion,
    reason = "i128::from widens MoneyRaw in standard-precision builds"
)]
fn liquidation_option_variation(
    cache: &Cache,
    account: &MarginAccount,
    currency: Currency,
    positions: &AHashMap<InstrumentId, Vec<&Position>>,
    bar_types: &mut Option<AHashMap<InstrumentId, Vec<BarType>>>,
) -> anyhow::Result<Option<i128>> {
    let mut upnl = 0_i128;

    for (instrument_id, variation) in account.option_variations() {
        let Some(instrument) = cache.instrument(&instrument_id) else {
            return Ok(None);
        };

        if instrument.settlement_currency() != currency {
            continue;
        }

        let positions = positions.get(&instrument_id).into_iter().flatten().copied();

        let Some(pnl) = variation.pending_equity(instrument, positions, |position| {
            liquidation_price(cache, &instrument_id, position.side, bar_types)
        })?
        else {
            return Ok(None);
        };

        upnl = upnl.checked_add(i128::from(pnl.raw())).ok_or_else(|| {
            anyhow::anyhow!("Cannot sum liquidation option variation for {instrument_id}: overflow")
        })?;
    }

    Ok(Some(upnl))
}

// Values a position for the liquidation check with the portfolio's price fallback: mark price,
// then the side-appropriate quote, then the last trade, then the most recent bar close.
fn liquidation_position_value(
    cache: &Cache,
    position: &Position,
    calculated_account: bool,
    bar_types: &mut Option<AHashMap<InstrumentId, Vec<BarType>>>,
) -> Option<Money> {
    if position.side == PositionSide::Flat {
        return Some(Money::zero(position.settlement_currency));
    }

    let instrument_id = &position.instrument_id;

    let Some(price) = liquidation_price(cache, instrument_id, position.side, bar_types) else {
        log::warn!(
            "Cannot value {} for liquidation, no mark, quote, trade or bar for {instrument_id}",
            position.id,
        );
        return None;
    };

    let value = if calculated_account && position.instrument_class.is_premium_based() {
        position.try_notional_value(price).map(|value| {
            if position.side == PositionSide::Short {
                -value
            } else {
                value
            }
        })
    } else {
        position.try_unrealized_pnl(price).map_err(Into::into)
    };

    value
        .inspect_err(|e| {
            log::warn!("Cannot value {} for liquidation: {e}", position.id);
        })
        .ok()
}

fn liquidation_price(
    cache: &Cache,
    instrument_id: &InstrumentId,
    side: PositionSide,
    bar_types: &mut Option<AHashMap<InstrumentId, Vec<BarType>>>,
) -> Option<Price> {
    let price_type = match side {
        PositionSide::Long => PriceType::Bid,
        PositionSide::Short => PriceType::Ask,
        PositionSide::Flat => return None,
    };

    let allows_non_positive = || {
        cache
            .instrument(instrument_id)
            .is_some_and(Instrument::allows_negative_price)
    };

    let is_valid = |price: &Price| {
        !price.is_sentinel() && (price.as_decimal() > Decimal::ZERO || allows_non_positive())
    };

    let quote_price = || {
        cache.quote(instrument_id).and_then(|quote| {
            let (price, size) = match price_type {
                PriceType::Bid => (quote.bid_price, quote.bid_size),
                _ => (quote.ask_price, quote.ask_size),
            };

            (is_valid(&price) && (price.as_decimal() > Decimal::ZERO || size.is_positive()))
                .then_some(price)
        })
    };

    // Bars closing together rank in the fallback order above, then mid, then the opposite quote
    // side, then by bar type, so the choice never depends on cache iteration order.
    // In a backtest `ts_init` is the bar close for open- and close-stamped bars alike
    let bar_close = || {
        // Index once per currency valuation, before any liquidation callbacks can change the cache
        let bar_types = bar_types.get_or_insert_with(|| liquidation_bar_types(cache));
        bar_types
            .get(instrument_id)
            .into_iter()
            .flatten()
            .filter_map(|bar_type| {
                let rank = match bar_type.spec().price_type {
                    PriceType::Index => return None,
                    PriceType::Mark => 0,
                    bar_price_type if bar_price_type == price_type => 1,
                    PriceType::Last => 2,
                    PriceType::Mid => 3,
                    PriceType::Bid | PriceType::Ask => 4,
                };

                cache
                    .bar(bar_type)
                    .filter(|bar| is_valid(&bar.close))
                    .map(|bar| ((Reverse(bar.ts_init), rank, bar.bar_type), bar.close))
            })
            .min_by_key(|(key, _)| *key)
            .map(|(_, close)| close)
    };

    cache
        .price(instrument_id, PriceType::Mark)
        .filter(is_valid)
        .or_else(quote_price)
        .or_else(|| cache.price(instrument_id, PriceType::Last).filter(is_valid))
        .or_else(bar_close)
}

fn liquidation_bar_types(cache: &Cache) -> AHashMap<InstrumentId, Vec<BarType>> {
    let mut by_instrument: AHashMap<InstrumentId, Vec<BarType>> = AHashMap::new();

    for source in [AggregationSource::External, AggregationSource::Internal] {
        for bar_type in cache.bar_types(None, None, source) {
            by_instrument
                .entry(bar_type.instrument_id())
                .or_default()
                .push(*bar_type);
        }
    }

    by_instrument
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, rc::Rc};

    use nautilus_common::{
        cache::Cache,
        clock::{Clock, VirtualClock},
    };
    use nautilus_core::UnixNanos;
    use nautilus_execution::models::fee::{FeeModelAny, MakerTakerFeeModel};
    use nautilus_model::{
        accounts::{Account, AccountAny, MarginAccount},
        data::{
            Bar, BarSpecification, BarType, InstrumentClose, MarkPriceUpdate, QuoteTick, TradeTick,
        },
        enums::{
            AccountType, AggregationSource, AggressorSide, BarAggregation, BookType,
            InstrumentCloseType, OmsType, OptionPremiumStyle, OrderSide, PriceType,
        },
        events::account::stubs::margin_account_state,
        identifiers::{InstrumentId, TradeId, Venue},
        instruments::{
            Instrument, InstrumentAny,
            stubs::{audusd_sim, futures_contract_es, gbpusd_sim, option_contract_appl},
        },
        types::{
            Currency, Money, Price, Quantity,
            price::{PRICE_ERROR, PRICE_UNDEF},
        },
    };
    use rstest::rstest;
    use rust_decimal_macros::dec;

    use super::*;
    use crate::{
        config::SimulatedVenueConfig,
        exchange::tests::{Dispatch, liquidation_position, setup_exchange},
    };

    #[derive(Clone, Copy)]
    enum LiquidationPriceSource {
        Mark,
        Quote,
        Trade,
        Bar,
    }

    #[rstest]
    #[case::mark(LiquidationPriceSource::Mark)]
    #[case::quote(LiquidationPriceSource::Quote)]
    #[case::trade(LiquidationPriceSource::Trade)]
    #[case::bar(LiquidationPriceSource::Bar)]
    fn test_liquidation_rejects_sentinel_prices(
        #[case] source: LiquidationPriceSource,
        #[values(
            InstrumentAny::CurrencyPair(audusd_sim()),
            InstrumentAny::FuturesContract(futures_contract_es(None, None))
        )]
        instrument: InstrumentAny,
        #[values(OrderSide::Buy, OrderSide::Sell)] side: OrderSide,
        #[values(Price::from_raw(PRICE_UNDEF, 0), Price::from_raw(PRICE_ERROR, 0))] sentinel: Price,
        #[values(false, true)] has_fallback: bool,
    ) {
        let mut cache = Cache::default();
        cache.add_instrument(instrument.clone()).unwrap();
        let position = liquidation_position(&instrument, side);
        let ts = UnixNanos::from(2);
        let bar_spec = BarSpecification::new(1, BarAggregation::Minute, PriceType::Last);
        let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::External);

        if has_fallback {
            let value = match side {
                OrderSide::Buy => dec!(90),
                OrderSide::Sell => dec!(110),
            };

            let close = Price::from_decimal_dp(value, instrument.price_precision()).unwrap();

            let bar = Bar::new(
                bar_type,
                close,
                close,
                close,
                close,
                Quantity::from("1"),
                ts,
                ts,
            );

            cache.add_bar(bar).unwrap();
        }

        match source {
            LiquidationPriceSource::Mark => {
                let mark = MarkPriceUpdate::new(instrument.id(), sentinel, ts, ts);
                cache.add_mark_price(mark).unwrap();
            }
            LiquidationPriceSource::Quote => {
                let valid = Price::from("100");
                let (bid, ask) = match side {
                    OrderSide::Buy => (sentinel, valid),
                    OrderSide::Sell => (valid, sentinel),
                };

                let quote = QuoteTick::new(
                    instrument.id(),
                    bid,
                    ask,
                    Quantity::from("1"),
                    Quantity::from("2"),
                    ts,
                    ts,
                );

                cache.add_quote(quote).unwrap();
            }
            LiquidationPriceSource::Trade => {
                let trade = TradeTick::new(
                    instrument.id(),
                    sentinel,
                    Quantity::from("1"),
                    AggressorSide::Sell,
                    TradeId::from("T-SENTINEL"),
                    ts,
                    ts,
                );

                cache.add_trade(trade).unwrap();
            }
            LiquidationPriceSource::Bar => {
                let invalid_spec =
                    BarSpecification::new(1, BarAggregation::Second, PriceType::Last);
                let invalid_type =
                    BarType::new(instrument.id(), invalid_spec, AggregationSource::Internal);
                let later = UnixNanos::from(3);

                let bar = Bar::new(
                    invalid_type,
                    sentinel,
                    sentinel,
                    sentinel,
                    sentinel,
                    Quantity::from("1"),
                    later,
                    later,
                );

                cache.add_bar(bar).unwrap();
            }
        }

        let mut bar_types = None;
        let actual = liquidation_position_value(&cache, &position, false, &mut bar_types);

        let expected = has_fallback.then(|| {
            let amount = dec!(-10) * instrument.multiplier().as_decimal();
            Money::from_decimal(amount, instrument.settlement_currency()).unwrap()
        });

        assert_eq!(actual, expected);
    }

    #[rstest]
    #[case(None)]
    #[case(Some("90.00000"))]
    fn test_liquidation_ignores_index_bar(#[case] eligible_close: Option<&str>) {
        let instrument = InstrumentAny::CurrencyPair(audusd_sim());
        let id = instrument.id();
        let mut cache = Cache::default();
        cache.add_instrument(instrument).unwrap();

        let mut add = |source, value, ts| {
            let bar_type = BarType::new(
                id,
                BarSpecification::new(1, BarAggregation::Minute, source),
                AggregationSource::External,
            );

            let price = Price::from(value);
            cache
                .add_bar(Bar::new(
                    bar_type,
                    price,
                    price,
                    price,
                    price,
                    Quantity::from(0),
                    ts,
                    ts,
                ))
                .unwrap();
        };

        if let Some(close) = eligible_close {
            add(PriceType::Mark, close, 1.into());
        }

        add(PriceType::Index, "10.00000", 2.into());

        assert_eq!(
            liquidation_price(&cache, &id, PositionSide::Long, &mut None),
            eligible_close.map(Price::from),
        );
    }

    #[rstest]
    #[case(false)]
    #[case(true)]
    fn test_liquidation_bar_index_keeps_instruments_and_sides_separate(#[case] reverse: bool) {
        let audusd = InstrumentAny::CurrencyPair(audusd_sim());
        let gbpusd = InstrumentAny::CurrencyPair(gbpusd_sim());
        let mut cache = Cache::default();
        for instrument in [&audusd, &gbpusd] {
            cache.add_instrument(instrument.clone()).unwrap();
        }

        let ts = UnixNanos::from(2);

        for (instrument, price_type, value, source) in [
            (
                &audusd,
                PriceType::Bid,
                dec!(90),
                AggregationSource::External,
            ),
            (
                &audusd,
                PriceType::Ask,
                dec!(110),
                AggregationSource::Internal,
            ),
            (
                &gbpusd,
                PriceType::Last,
                dec!(100),
                AggregationSource::External,
            ),
        ] {
            let spec = BarSpecification::new(1, BarAggregation::Minute, price_type);
            let bar_type = BarType::new(instrument.id(), spec, source);
            let close = Price::from_decimal_dp(value, instrument.price_precision()).unwrap();

            let bar = Bar::new(
                bar_type,
                close,
                close,
                close,
                close,
                Quantity::from("1"),
                ts,
                ts,
            );

            cache.add_bar(bar).unwrap();
        }

        let mut positions = [
            (liquidation_position(&audusd, OrderSide::Buy), dec!(-10)),
            (liquidation_position(&audusd, OrderSide::Sell), dec!(-10)),
            (liquidation_position(&gbpusd, OrderSide::Buy), dec!(0)),
        ];

        if reverse {
            positions.reverse();
        }

        let mut bar_types = None;
        let actual: Vec<_> = positions
            .iter()
            .map(|(position, _)| {
                liquidation_position_value(&cache, position, false, &mut bar_types)
            })
            .collect();

        let expected: Vec<_> = positions
            .iter()
            .map(|(_, amount)| Some(Money::from_decimal(*amount, Currency::USD()).unwrap()))
            .collect();

        assert_eq!(actual, expected);
    }

    #[rstest]
    #[case::long(false, false, "2 USD")]
    #[case::hedged(true, false, "-20 USD")]
    #[case::different_account(false, true, "2 USD")]
    fn test_futures_style_liquidation_uses_pending_variation(
        #[case] hedged: bool,
        #[case] different_account: bool,
        #[case] expected: &str,
    ) {
        let mut option = option_contract_appl();
        option.premium_style = Some(OptionPremiumStyle::FuturesStyle);
        let instrument = option.into_any();
        let instrument_id = instrument.id();
        let mut positions = vec![liquidation_position(&instrument, OrderSide::Buy)];
        if hedged {
            positions.push(liquidation_position(&instrument, OrderSide::Sell));
        }

        let mut account = MarginAccount::new(margin_account_state(), true);
        account.initialize_option_variations();

        for position in &positions {
            account
                .record_option_variation_fill(&instrument, &position.events[0])
                .unwrap();
        }

        let clearing = InstrumentClose::new(
            instrument_id,
            Price::from("101.00"),
            InstrumentCloseType::Settlement,
            1.into(),
            1.into(),
        );

        account
            .settle_option_variation(&instrument, clearing)
            .unwrap();

        if different_account {
            let mut fill = positions[0].events[0].clone();
            fill.account_id = AccountId::from("OTHER-001");
            positions.push(Position::new(&instrument, fill));
        }

        let mut cache = Cache::default();
        cache.add_instrument(instrument).unwrap();
        let qty = Quantity::from(1);

        let (bid, ask) = if hedged {
            ("90.00", "110.00")
        } else {
            ("103.00", "104.00")
        };

        let quote = QuoteTick::new(
            instrument_id,
            Price::from(bid),
            Price::from(ask),
            qty,
            qty,
            2.into(),
            2.into(),
        );

        cache.add_quote(quote).unwrap();

        let currency = Currency::USD();
        #[allow(
            clippy::useless_conversion,
            reason = "i128::from widens MoneyRaw in standard-precision builds"
        )]
        let expected = i128::from(Money::from(expected).raw());
        let position_refs: Vec<&Position> = positions.iter().collect();
        let pnl =
            liquidation_equity_adjustment(&cache, &account, currency, &position_refs).unwrap();
        assert_eq!(pnl, Some(expected));
    }

    #[rstest]
    #[case::future(false, None, OrderSide::Buy, "3 USD")]
    #[case::futures_style(true, Some(OptionPremiumStyle::FuturesStyle), OrderSide::Buy, "3 USD")]
    #[case::upfront_long(true, Some(OptionPremiumStyle::Upfront), OrderSide::Buy, "103 USD")]
    #[case::legacy_short(true, None, OrderSide::Sell, "-104 USD")]
    fn test_liquidation_equity_marks_owned_positions_listed_on_another_venue(
        #[case] option_instrument: bool,
        #[case] premium_style: Option<OptionPremiumStyle>,
        #[case] side: OrderSide,
        #[case] expected_value: &str,
    ) {
        let mut exchange = setup_exchange(Dispatch::Queued);
        let instrument_id = InstrumentId::from("DELIVERED.OTHER");

        let instrument = if option_instrument {
            let mut option = option_contract_appl();
            option.id = instrument_id;
            option.premium_style = premium_style;
            option.into_any()
        } else {
            let mut future = futures_contract_es(None, None);
            future.id = instrument_id;
            future.multiplier = Quantity::from(1);
            future.into_any()
        };

        let mut state = margin_account_state();
        state.account_id = AccountId::from("SIM-001");

        let mut account = MarginAccount::new(state, true);
        account.initialize_option_variations();
        account.update_maintenance_margin(instrument_id, Money::from("1000000 USD"));
        let mut fill = liquidation_position(&instrument, side).events.remove(0);
        fill.account_id = account.id();
        let position = Position::new(&instrument, fill);

        if premium_style == Some(OptionPremiumStyle::FuturesStyle) {
            account
                .record_option_variation_fill(&instrument, &position.events[0])
                .unwrap();
        }

        let expected_equity =
            account.balance_total(Some(Currency::USD())).unwrap() + Money::from(expected_value);
        #[allow(
            clippy::useless_conversion,
            reason = "i128::from widens MoneyRaw in standard-precision builds"
        )]
        let expected_equity = i128::from(expected_equity.raw());

        {
            let mut cache = exchange.cache.borrow_mut();
            cache.add_account(AccountAny::Margin(account)).unwrap();
            cache.add_instrument(instrument).unwrap();
            cache
                .add_position_without_order(&position, OmsType::Netting)
                .unwrap();
            cache
                .add_quote(QuoteTick::new(
                    instrument_id,
                    Price::from("103.00"),
                    Price::from("104.00"),
                    Quantity::from(1),
                    Quantity::from(1),
                    1.into(),
                    1.into(),
                ))
                .unwrap();
        }

        exchange.liquidation_trigger_ratio = Some(LiquidationRatio::new(2.0).unwrap());
        let plan = exchange.plan_liquidations().unwrap().unwrap();

        let [trigger] = plan.triggers.as_slice() else {
            panic!("expected one liquidation trigger");
        };

        assert_eq!(plan.account_id, position.account_id);
        assert_eq!(trigger.currency, Currency::USD());
        assert_eq!(trigger.equity, expected_equity);
    }

    #[rstest]
    fn test_plan_liquidations_with_no_open_positions_returns_empty_plan() {
        let mut exchange = setup_exchange(Dispatch::Queued);
        let account = MarginAccount::new(margin_account_state(), false);
        let expected_account_id = account.id();
        exchange
            .cache
            .borrow_mut()
            .add_account(AccountAny::Margin(account))
            .unwrap();
        exchange.liquidation_trigger_ratio = Some(LiquidationRatio::new(1.0).unwrap());

        let plan = exchange
            .plan_liquidations()
            .unwrap()
            .expect("margin account with liquidation enabled should return an empty plan");

        assert_eq!(plan.account_id, expected_account_id);
        assert!(plan.triggers.is_empty());
    }

    #[rstest]
    #[case(false, 1.0, Ok(false))]
    #[case(true, 1.0, Ok(true))]
    #[case(false, f64::NAN, Ok(false))]
    #[case(
        true,
        f64::NAN,
        Err("Liquidation trigger ratio must be positive and finite, was NaN")
    )]
    fn test_liquidation_enabled(
        #[case] enabled: bool,
        #[case] ratio: f64,
        #[case] expected: Result<bool, &str>,
    ) {
        let cache = Rc::new(RefCell::new(Cache::default()));
        let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::new()));
        let mut config = SimulatedVenueConfig::builder()
            .venue(Venue::new("SIM"))
            .oms_type(OmsType::Netting)
            .account_type(AccountType::Margin)
            .book_type(BookType::L1_MBP)
            .starting_balances(vec![Money::new(1_000.0, Currency::USD())])
            .liquidation_enabled(enabled)
            .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
            .build()
            .unwrap();
        config.liquidation_trigger_ratio = ratio;

        let actual = SimulatedExchange::new(config, cache, clock)
            .map(|exchange| exchange.liquidation_enabled())
            .map_err(|e| e.to_string());

        assert_eq!(actual.as_ref().copied().map_err(String::as_str), expected);
    }

    #[rstest]
    #[case(1.2, 6, 5, true)]
    #[case(1.2_f64.next_down(), 6, 5, false)]
    #[case(0.3, 9, 30, true)]
    #[case(1.5, i128::MAX, i128::MAX, true)]
    #[case(1.2, -6, -5, true)]
    #[case(1.2, -5, -5, false)]
    #[case(f64::MAX, i128::MAX, 1, true)]
    #[case(f64::MAX, -1, -1, false)]
    #[case(f64::from_bits(1), 1, i128::MAX, false)]
    #[case(f64::from_bits(1), 0, i128::MAX, true)]
    #[case(f64::from_bits(1), 0, -1, false)]
    fn test_liquidation_ratio_comparison(
        #[case] ratio: f64,
        #[case] equity: i128,
        #[case] maintenance: i128,
        #[case] breached: bool,
    ) {
        assert_eq!(
            LiquidationRatio::new(ratio)
                .unwrap()
                .breached(equity, maintenance),
            breached
        );
    }
}
