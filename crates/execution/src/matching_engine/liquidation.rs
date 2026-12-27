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

//! Checks margin accounts for liquidation at account and settlement currency level.

use std::cmp::Reverse;

use ahash::AHashMap;
use nautilus_common::cache::Cache;
use nautilus_core::UnixNanos;
use nautilus_model::{
    accounts::{Account, MarginAccount},
    data::BarType,
    enums::{AggregationSource, OptionPremiumStyle, PositionSide, PriceType},
    identifiers::{AccountId, InstrumentId, Venue},
    instruments::Instrument,
    orders::{Order, OrderAny},
    position::Position,
    types::{
        Currency, Money, Price,
        fixed::{check_float_precision, fixed_i128_to_f64},
    },
};
use ruint::aliases::U256;
use rust_decimal::Decimal;
use ustr::Ustr;

use super::OrderMatchingEngine;

/// Returns whether a matching engine generated `order` to liquidate a position.
#[must_use]
pub fn is_liquidation_order(order: &OrderAny) -> bool {
    let tag = liquidation_tag(order.instrument_id().venue);
    order.tags().is_some_and(|tags| tags.contains(&tag))
}

pub(super) fn liquidation_tag(venue: Venue) -> Ustr {
    Ustr::from(&format!("LIQUIDATION_{venue}_CLOSE"))
}

/// The settlement currencies of a margin account which breached its liquidation trigger ratio.
#[derive(Debug)]
pub struct LiquidationPlan {
    /// The account to liquidate.
    pub account_id: AccountId,
    /// The breached currencies, in account balance order.
    pub triggers: Vec<LiquidationTrigger>,
    /// Why each currency was skipped whose open positions cannot all be valued.
    pub skipped: Vec<String>,
    ratio: f64,
}

impl LiquidationPlan {
    /// Liquidates each breached currency across the venue's matching `engines`.
    ///
    /// Closes only the positions held by `account_id` when given.
    pub fn execute(
        self,
        engines: &mut [&mut OrderMatchingEngine],
        ts_now: UnixNanos,
        cancel_open_orders: bool,
        account_id: Option<AccountId>,
    ) {
        for trigger in self.triggers {
            log::warn!(
                "LIQUIDATION triggered for account {} currency {}: equity={:.4}, maintenance={:.4}, ratio={}",
                self.account_id,
                trigger.currency,
                fixed_i128_to_f64(trigger.equity),
                fixed_i128_to_f64(trigger.maintenance),
                self.ratio,
            );

            for engine in &mut *engines {
                engine.liquidate_account_positions(
                    ts_now,
                    cancel_open_orders,
                    trigger.currency,
                    account_id,
                );
            }
        }
    }
}

/// A settlement currency whose equity breached the liquidation trigger ratio.
#[derive(Debug)]
pub struct LiquidationTrigger {
    /// The breached settlement currency.
    pub currency: Currency,
    /// The raw equity in `currency`.
    pub equity: i128,
    maintenance: i128,
}

/// The equity to maintenance margin ratio at or below which a settlement currency is liquidated.
#[derive(Debug)]
pub struct LiquidationRatio {
    value: f64,
    numerator: U256,
    denominator: U256,
}

impl LiquidationRatio {
    /// Creates a new [`LiquidationRatio`] instance.
    ///
    /// # Errors
    ///
    /// Returns an error if `value` is not positive and finite.
    pub fn new(value: f64) -> anyhow::Result<Self> {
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

    /// Returns the settlement currencies of `account` which breach this ratio.
    ///
    /// A currency is skipped until all of its open positions can be valued. Prices come from
    /// `market_data`, which can be the same cache. A mark price missing there comes from `cache`.
    ///
    /// # Errors
    ///
    /// Returns an error if a balance, position value, or margin cannot be calculated exactly.
    #[allow(
        clippy::useless_conversion,
        reason = "i128::from widens MoneyRaw in standard-precision builds"
    )]
    pub fn plan(
        &self,
        cache: &Cache,
        market_data: &Cache,
        account: &MarginAccount,
    ) -> anyhow::Result<LiquidationPlan> {
        let account_id = account.id();
        let currencies: Vec<Currency> = account.currencies();

        let open_positions: Vec<Position> = cache
            .positions_open(None, None, None, Some(&account_id), None)
            .into_iter()
            .map(|p| p.clone_without_events())
            .collect();

        // Pre-bucket position indices by settlement currency to avoid repeated full scans.
        let mut positions_by_currency: AHashMap<Currency, Vec<usize>> = AHashMap::new();
        for (i, p) in open_positions.iter().enumerate() {
            positions_by_currency
                .entry(p.settlement_currency)
                .or_default()
                .push(i);
        }

        let mut triggers = Vec::new();
        let mut skipped = Vec::new();

        for currency in currencies {
            let Some(indices) = positions_by_currency.get(&currency) else {
                continue;
            };

            let Some(balance) = account.balance(Some(currency)) else {
                continue;
            };

            // The precision checks keep balance, PnL, and margin on the same raw scale
            check_float_precision(currency.precision.max(balance.total.currency.precision))
                .map_err(|e| {
                    anyhow::anyhow!(
                        "Cannot check liquidation balance for {account_id} ({currency}): {e}"
                    )
                })?;

            let Some(adjustment) = liquidation_equity_adjustment(
                cache,
                market_data,
                account,
                currency,
                &open_positions,
                indices,
                &mut skipped,
            )?
            else {
                continue; // defer until all positions are priced
            };

            let equity = i128::from(balance.total.raw()).checked_add(adjustment).ok_or_else(|| {
                anyhow::anyhow!("Cannot calculate liquidation equity for {account_id} ({currency}): overflow")
            })?;

            for margin in account.margins_in(currency) {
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

            let maintenance = i128::from(account.total_maintenance_margin(currency).raw());
            if maintenance == 0 || !self.breached(equity, maintenance) {
                continue;
            }

            triggers.push(LiquidationTrigger {
                currency,
                equity,
                maintenance,
            });
        }

        Ok(LiquidationPlan {
            account_id,
            triggers,
            skipped,
            ratio: self.value,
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
    market_data: &Cache,
    account: &MarginAccount,
    currency: Currency,
    positions: &[Position],
    indices: &[usize],
    skipped: &mut Vec<String>,
) -> anyhow::Result<Option<i128>> {
    let mut adjustment = 0_i128;
    let mut bar_types = None;
    let mut option_positions = AHashMap::<_, Vec<_>>::new();

    for &i in indices {
        let position = &positions[i];
        if cache
            .instrument(&position.instrument_id)
            .is_some_and(|instrument| {
                instrument.premium_style() == Some(OptionPremiumStyle::FuturesStyle)
            })
        {
            if position.account_id == account.id() {
                option_positions
                    .entry(position.instrument_id)
                    .or_default()
                    .push(position);
            }

            continue;
        }

        let value = match liquidation_position_value(
            cache,
            market_data,
            position,
            account.calculate_account_state,
            &mut bar_types,
        ) {
            Ok(value) => value,
            Err(reason) => {
                skipped.push(reason);
                return Ok(None);
            }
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

    let Some(option_variation) = liquidation_option_variation(
        cache,
        market_data,
        account,
        currency,
        &option_positions,
        &mut bar_types,
    )?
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
    market_data: &Cache,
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
            liquidation_price(cache, market_data, &instrument_id, position.side, bar_types)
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
// then the side-appropriate quote, then the last trade, then the most recent bar close. Returns the
// reason when it cannot.
fn liquidation_position_value(
    cache: &Cache,
    market_data: &Cache,
    position: &Position,
    calculated_account: bool,
    bar_types: &mut Option<AHashMap<InstrumentId, Vec<BarType>>>,
) -> Result<Money, String> {
    if position.side == PositionSide::Flat {
        return Ok(Money::zero(position.settlement_currency));
    }

    let instrument_id = &position.instrument_id;

    let Some(price) =
        liquidation_price(cache, market_data, instrument_id, position.side, bar_types)
    else {
        return Err(format!(
            "Cannot value {} for liquidation, no mark, quote, trade or bar for {instrument_id}",
            position.id,
        ));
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

    value.map_err(|e| format!("Cannot value {} for liquidation: {e}", position.id))
}

fn liquidation_price(
    cache: &Cache,
    market_data: &Cache,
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
        market_data.quote(instrument_id).and_then(|quote| {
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
        let bar_types = bar_types.get_or_insert_with(|| liquidation_bar_types(market_data));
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

                market_data
                    .bar(bar_type)
                    .filter(|bar| is_valid(&bar.close))
                    .map(|bar| ((Reverse(bar.ts_init), rank, bar.bar_type), bar.close))
            })
            .min_by_key(|(key, _)| *key)
            .map(|(_, close)| close)
    };

    market_data
        .price(instrument_id, PriceType::Mark)
        .or_else(|| cache.price(instrument_id, PriceType::Mark))
        .filter(is_valid)
        .or_else(quote_price)
        .or_else(|| {
            market_data
                .price(instrument_id, PriceType::Last)
                .filter(is_valid)
        })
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
    use nautilus_model::{
        data::{Bar, BarSpecification, InstrumentClose, MarkPriceUpdate, QuoteTick, TradeTick},
        enums::{AggressorSide, BarAggregation, InstrumentCloseType, OrderSide, OrderType},
        events::account::stubs::margin_account_state,
        identifiers::TradeId,
        instruments::{
            InstrumentAny,
            stubs::{audusd_sim, futures_contract_es, gbpusd_sim, option_contract_appl},
        },
        orders::{OrderTestBuilder, stubs::TestOrderEventStubs},
        types::{
            Quantity,
            price::{PRICE_ERROR, PRICE_UNDEF},
        },
    };
    use rstest::rstest;
    use rust_decimal_macros::dec;

    use super::*;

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
        let actual =
            liquidation_position_value(&cache, &cache, &position, false, &mut bar_types).ok();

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
            liquidation_price(&cache, &cache, &id, PositionSide::Long, &mut None),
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
                liquidation_position_value(&cache, &cache, position, false, &mut bar_types).ok()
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
        let indices: Vec<_> = (0..positions.len()).collect();
        let pnl = liquidation_equity_adjustment(
            &cache,
            &cache,
            &account,
            currency,
            &positions,
            &indices,
            &mut Vec::new(),
        )
        .unwrap();
        assert_eq!(pnl, Some(expected));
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

    fn liquidation_position(instrument: &InstrumentAny, side: OrderSide) -> Position {
        let order = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument.id())
            .side(side)
            .quantity(Quantity::from("1"))
            .build();
        let price = Price::from_decimal_dp(dec!(100), instrument.price_precision()).unwrap();
        let fill = TestOrderEventStubs::filled(
            &order,
            instrument,
            None,
            None,
            Some(price),
            None,
            None,
            None,
            None,
            None,
        );
        Position::new(instrument, fill.into())
    }
}
