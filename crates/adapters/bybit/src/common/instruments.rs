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

//! Instrument metadata and definition changes for the Bybit adapter.

use std::sync::Arc;

use ahash::{AHashMap, AHashSet};
use anyhow::Context;
use nautilus_common::{live::sender::EventSender, messages::DataEvent};
use nautilus_core::{AtomicMap, Params};
use nautilus_model::{
    identifiers::InstrumentId,
    instruments::{Instrument, InstrumentAny},
    types::{Price, fixed::FIXED_PRECISION},
};
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::Value;
use ustr::Ustr;

use crate::common::{
    consts::BYBIT_VENUE, enums::BybitProductType, models::OptionPriceStep,
    parse::parse_exact_decimal,
};

const OPTION_PRICE_STEPS_KEY: &str = "tick_size_steps";

/// Returns `true` if the economically meaningful fields of two instruments differ.
///
/// [`InstrumentAny`]'s `PartialEq` compares only the instrument ID, and definitions carry
/// per-fetch timestamps that always change - so neither is usable for detecting "real" updates.
/// This compares the fields a strategy prices and sizes against, ignoring timestamps.
pub(crate) fn economics_differ(a: &InstrumentAny, b: &InstrumentAny) -> bool {
    a.margin_init() != b.margin_init()
        || a.margin_maint() != b.margin_maint()
        || a.price_precision() != b.price_precision()
        || a.size_precision() != b.size_precision()
        || a.price_increment() != b.price_increment()
        || a.size_increment() != b.size_increment()
        || a.multiplier() != b.multiplier()
        || a.lot_size() != b.lot_size()
        || a.min_quantity() != b.min_quantity()
        || a.max_quantity() != b.max_quantity()
        || a.min_notional() != b.min_notional()
        || a.max_notional() != b.max_notional()
        || a.min_price() != b.min_price()
        || a.max_price() != b.max_price()
        || option_price_steps(a) != option_price_steps(b)
}

pub(crate) fn option_price_grid_differ(a: &InstrumentAny, b: &InstrumentAny) -> bool {
    let previous_steps = option_price_steps(a);
    let current_steps = option_price_steps(b);
    previous_steps != current_steps
        || (matches!(b, InstrumentAny::CryptoOption(_))
            && current_steps.is_none()
            && a.price_increment() != b.price_increment())
}

pub(crate) fn option_definition_is_stale(
    current: Option<&InstrumentAny>,
    instrument: &InstrumentAny,
) -> bool {
    matches!(instrument, InstrumentAny::CryptoOption(_))
        && current.is_some_and(|current| current.ts_init() > instrument.ts_init())
}

/// Compares a fresh instrument snapshot against cached definitions, emitting [`DataEvent::Data`]
/// events for new and economically-changed instruments.
///
/// The cache is updated to reflect each meaningful change regardless of subscription, while emissions
/// are gated by `subscriptions`: only subscribed instruments produce events. Pass `None` to emit for
/// all changes (e.g. a venue-wide subscription).
pub fn diff_and_emit_instruments(
    new_instruments: &[InstrumentAny],
    cached: &mut AHashMap<InstrumentId, InstrumentAny>,
    subscriptions: Option<&AHashSet<InstrumentId>>,
    sender: &EventSender<DataEvent>,
) {
    let is_subscribed = |id: &InstrumentId| subscriptions.is_none_or(|subs| subs.contains(id));

    for instrument in new_instruments {
        let id = instrument.id();
        let changed = cached
            .get(&id)
            .is_none_or(|prev| economics_differ(prev, instrument));

        if changed {
            cached.insert(id, instrument.clone());
            if is_subscribed(&id)
                && let Err(e) = sender.send(DataEvent::Data(instrument.clone().into()))
            {
                log::error!("Failed to emit instrument event: {e}");
            }
        }
    }
}

pub(crate) fn cash_order_price<T>(price: Option<T>, order_iv: Option<&str>) -> Option<T> {
    price.filter(|_| order_iv.is_none_or(|iv| iv.trim().is_empty()))
}

pub(crate) fn validate_cached_option_price(
    cache: &AtomicMap<Ustr, InstrumentAny>,
    product_type: BybitProductType,
    instrument_id: InstrumentId,
    price: Option<Price>,
) -> anyhow::Result<()> {
    if product_type == BybitProductType::Option
        && let Some(price) = price
    {
        validate_option_price_in_cache(&cache.load(), instrument_id, price)?;
    }

    Ok(())
}

pub(crate) fn validate_option_price_in_cache(
    instruments: &AHashMap<Ustr, InstrumentAny>,
    instrument_id: InstrumentId,
    price: Price,
) -> anyhow::Result<()> {
    let instrument = instruments
        .get(&instrument_id.symbol.inner())
        .with_context(|| {
            format!("load the Bybit option instrument {instrument_id} before sending a price")
        })?;

    validate_option_price(instrument_id, instrument, price)
}

pub(crate) fn validate_order_price(
    product_type: BybitProductType,
    instrument_id: InstrumentId,
    instrument: &InstrumentAny,
    price: Option<Price>,
) -> anyhow::Result<()> {
    if product_type == BybitProductType::Option
        && let Some(price) = price
    {
        validate_option_price(instrument_id, instrument, price)?;
    }

    Ok(())
}

fn validate_option_price(
    instrument_id: InstrumentId,
    instrument: &InstrumentAny,
    price: Price,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        instrument_id.venue == *BYBIT_VENUE
            && instrument.id() == instrument_id
            && matches!(instrument, InstrumentAny::CryptoOption(_)),
        "invalid Bybit option definition {} for {instrument_id}",
        instrument.id()
    );
    anyhow::ensure!(
        !price.is_sentinel() && price.precision <= FIXED_PRECISION && price.is_positive(),
        "Bybit option order price must be positive and representable"
    );

    let tick = if let Some(steps) = option_price_steps(instrument) {
        find_option_tick(steps, price)?
    } else {
        instrument.price_increment()
    };

    anyhow::ensure!(
        !tick.is_sentinel()
            && tick.precision <= FIXED_PRECISION
            && tick.is_positive()
            && price.raw() % tick.raw() == 0,
        "Bybit option price {price} must be a multiple of tick size {tick}"
    );
    Ok(())
}

fn find_option_tick(steps: &Value, price: Price) -> anyhow::Result<Price> {
    let steps = steps
        .as_array()
        .context("invalid cached Bybit option tick size steps")?;
    let price_value = price.as_decimal();
    let mut expected_min = Some(Decimal::ZERO);
    let mut tick = None;

    for step in steps {
        let step = OptionPriceStep::<&str>::deserialize(step)
            .context("invalid cached Bybit option tick size step")?;
        let band = parse_option_band(&step, expected_min)?;
        if band.min < price_value && band.max.is_none_or(|max| price_value <= max) {
            tick = Some(band.tick_size);
        }

        expected_min = band.max;
    }

    tick.with_context(|| format!("Bybit option price {price} is outside the tick size bands"))
}

pub(crate) fn option_price_metadata(
    increment: Price,
    steps: &[OptionPriceStep],
) -> anyhow::Result<(Price, Option<Params>)> {
    if steps.is_empty() {
        return Ok((increment, None));
    }

    let mut precision = increment.precision;
    let mut canonical_steps = Vec::with_capacity(steps.len());
    let mut expected_min = Some(Decimal::ZERO);
    for step in steps {
        let band = parse_option_band(&step.as_borrowed(), expected_min)?;
        precision = precision.max(band.tick_size.precision);
        expected_min = band.max;

        let step = OptionPriceStep {
            min: band.min.to_string(),
            max: band.max.map_or_else(String::new, |max| max.to_string()),
            tick_size: band.tick_size.to_string(),
        };

        canonical_steps.push(step);
    }

    let steps = Arc::new(serde_json::to_value(canonical_steps)?);
    let info = Params::from_shared([(OPTION_PRICE_STEPS_KEY.to_string(), steps)].into());
    let increment = Price::from_decimal_dp(increment.as_decimal(), precision)?;
    Ok((increment, Some(info)))
}

struct OptionPriceBand {
    min: Decimal,
    max: Option<Decimal>,
    tick_size: Price,
}

fn parse_option_band(
    step: &OptionPriceStep<&str>,
    expected_min: Option<Decimal>,
) -> anyhow::Result<OptionPriceBand> {
    let min = parse_exact_decimal(step.min)
        .context("invalid option tickSizeStep min")?
        .normalize();

    let max = if step.max.is_empty() {
        None
    } else {
        let max = parse_exact_decimal(step.max)
            .context("invalid option tickSizeStep max")?
            .normalize();
        Some(max)
    };

    anyhow::ensure!(
        expected_min == Some(min) && max.is_none_or(|max| min < max),
        "option tickSizeStep must contain contiguous increasing bands starting at zero"
    );

    let tick_size = parse_exact_decimal(step.tick_size)
        .context("invalid option tickSizeStep tickSize")?
        .normalize();
    anyhow::ensure!(
        tick_size > Decimal::ZERO,
        "option tickSizeStep tickSize must be positive"
    );
    anyhow::ensure!(
        tick_size.scale() <= u32::from(FIXED_PRECISION),
        "option tickSizeStep tickSize exceeds supported price precision"
    );
    let tick_size = Price::from_decimal_dp(tick_size, tick_size.scale() as u8)
        .context("option tickSizeStep tickSize is outside supported price range")?;

    Ok(OptionPriceBand {
        min,
        max,
        tick_size,
    })
}

fn option_price_steps(instrument: &InstrumentAny) -> Option<&Value> {
    let InstrumentAny::CryptoOption(option) = instrument else {
        return None;
    };

    option.info.as_ref()?.get(OPTION_PRICE_STEPS_KEY)
}

#[cfg(test)]
mod tests {
    use nautilus_core::UnixNanos;
    use nautilus_model::{
        data::Data,
        identifiers::{InstrumentId, Symbol},
        instruments::{CryptoPerpetual, InstrumentAny},
        types::{Currency, Money, Price, Quantity},
    };
    use rstest::rstest;
    use rust_decimal::Decimal;

    use super::*;
    use crate::{
        common::{
            parse::parse_option_instrument,
            testing::{eth_option_instrument, load_test_json},
        },
        http::models::BybitInstrumentOptionResponse,
    };

    #[rstest]
    #[case::eth_minimum("eth", "0.01", None)]
    #[case::eth_fine("eth", "4.79", None)]
    #[case::eth_adjacent_below("eth", "4.99", None)]
    #[case::eth_boundary("eth", "5.00", None)]
    #[case::eth_adjacent_above("eth", "5.01", Some("0.1"))]
    #[case::eth_first_coarse_price("eth", "5.10", None)]
    #[case::eth_unbounded("eth", "100000.20", None)]
    #[case::eth_off_fine_grid("eth", "4.795", Some("0.01"))]
    #[case::btc_minimum("btc", "1", None)]
    #[case::btc_adjacent_below("btc", "99", None)]
    #[case::btc_boundary("btc", "100", None)]
    #[case::btc_adjacent_above("btc", "101", Some("5"))]
    #[case::btc_first_coarse_price("btc", "105", None)]
    #[case::btc_unbounded("btc", "1200000", None)]
    fn test_option_price_steps_validate_positive_multiples(
        #[case] underlying: &str,
        #[case] price: &str,
        #[case] rejected_tick: Option<&str>,
    ) {
        let filename = format!("http_get_instruments_option_{underlying}_price_steps.json");
        let json = load_test_json(&filename);
        let response: BybitInstrumentOptionResponse = serde_json::from_str(&json).unwrap();
        let ts = UnixNanos::default();
        let instrument = parse_option_instrument(&response.result.list[0], ts, ts).unwrap();
        let price = Price::from(price);

        let result = validate_option_price(instrument.id(), &instrument, price);

        if let Some(tick) = rejected_tick {
            assert_eq!(
                result.unwrap_err().to_string(),
                format!("Bybit option price {price} must be a multiple of tick size {tick}")
            );
        } else {
            result.unwrap();
        }
    }

    #[rstest]
    #[case::eth_boundary("eth", "5", "0.01")]
    #[case::eth_above("eth", "5.01", "0.1")]
    #[case::btc_boundary("btc", "100", "1")]
    #[case::btc_above("btc", "101", "5")]
    fn test_option_price_steps_use_inclusive_upper_bound(
        #[case] underlying: &str,
        #[case] price: &str,
        #[case] tick: &str,
    ) {
        let filename = format!("http_get_instruments_option_{underlying}_price_steps.json");
        let json = load_test_json(&filename);
        let response: BybitInstrumentOptionResponse = serde_json::from_str(&json).unwrap();
        let ts = UnixNanos::default();
        let instrument = parse_option_instrument(&response.result.list[0], ts, ts).unwrap();
        let steps = option_price_steps(&instrument).unwrap();
        let price = Price::from(price);

        let actual = find_option_tick(steps, price).unwrap();

        assert_eq!(actual, Price::from(tick));
    }

    #[rstest]
    #[case::zero("0", "Bybit option order price must be positive and representable")]
    #[case::negative("-0.1", "Bybit option order price must be positive and representable")]
    #[case::off_grid("4.79", "Bybit option price 4.79 must be a multiple of tick size 0.1")]
    fn test_option_price_steps_reject_invalid_prices_with_scalar_fallback(
        #[case] price: &str,
        #[case] reason: &str,
    ) {
        let json = load_test_json("http_get_instruments_option.json");
        let response: BybitInstrumentOptionResponse = serde_json::from_str(&json).unwrap();
        let ts = UnixNanos::default();
        let instrument = parse_option_instrument(&response.result.list[0], ts, ts).unwrap();

        let result = validate_option_price(instrument.id(), &instrument, Price::from(price));

        validate_option_price(instrument.id(), &instrument, Price::from("4.7")).unwrap();
        assert_eq!(result.unwrap_err().to_string(), reason);
    }

    #[rstest]
    #[case::wrong_requested_venue(false)]
    #[case::wrong_cached_venue(true)]
    fn test_option_price_steps_require_matching_bybit_instrument(#[case] foreign_cache: bool) {
        let mut instrument = eth_option_instrument(0.into());
        let bybit = instrument.id();
        let foreign = InstrumentId::new(bybit.symbol, "OTHER".into());
        let (request, cached) = if foreign_cache {
            (bybit, foreign)
        } else {
            (foreign, bybit)
        };

        let InstrumentAny::CryptoOption(option) = &mut instrument else {
            panic!("expected an option instrument");
        };

        option.id = cached;
        let cache = AtomicMap::new();
        cache.insert(bybit.symbol.inner(), instrument);

        let error = validate_cached_option_price(
            &cache,
            BybitProductType::Option,
            request,
            Some(Price::from("4.79")),
        )
        .unwrap_err();

        assert_eq!(
            error.to_string(),
            format!("invalid Bybit option definition {cached} for {request}")
        );
    }

    /// Builds a BTCUSDT linear perp with the given economic fields; everything else is fixed so a
    /// single varied field is what the diff sees.
    fn perp(
        margin_init: Decimal,
        size_increment: Quantity,
        min_notional: Option<Money>,
    ) -> InstrumentAny {
        InstrumentAny::CryptoPerpetual(
            CryptoPerpetual::builder()
                .instrument_id(InstrumentId::from("BTCUSDT-LINEAR.BYBIT"))
                .raw_symbol(Symbol::from("BTCUSDT-LINEAR"))
                .base_currency(Currency::BTC())
                .quote_currency(Currency::USDT())
                .settlement_currency(Currency::USDT())
                .is_inverse(false)
                .price_precision(1)
                .size_precision(3)
                .price_increment(Price::from("0.1"))
                .size_increment(size_increment)
                .min_quantity(Quantity::from("0.001"))
                .margin_init(margin_init)
                .maybe_min_notional(min_notional)
                .ts_event(UnixNanos::default())
                .ts_init(UnixNanos::default())
                .build()
                .unwrap(),
        )
    }

    fn default_perp() -> InstrumentAny {
        perp(Decimal::ZERO, Quantity::from("0.001"), None)
    }

    #[rstest]
    fn test_emits_for_new_instrument() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let instrument = default_perp();
        let mut cached = AHashMap::new();

        diff_and_emit_instruments(
            std::slice::from_ref(&instrument),
            &mut cached,
            None,
            &tx.into(),
        );

        match rx.try_recv().expect("expected instrument event") {
            DataEvent::Data(Data::Instrument(emitted)) => assert_eq!(emitted.id(), instrument.id()),
            _ => panic!("expected Instrument event"),
        }
        assert!(cached.contains_key(&instrument.id()));
    }

    #[rstest]
    fn test_no_emit_when_unchanged() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let instrument = default_perp();
        let mut cached = AHashMap::new();
        cached.insert(instrument.id(), default_perp());

        diff_and_emit_instruments(&[instrument], &mut cached, None, &tx.into());

        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    fn test_emits_on_margin_change() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let id = default_perp().id();
        let mut cached = AHashMap::new();
        cached.insert(id, default_perp());

        // Same instrument, higher initial margin.
        let updated = perp(Decimal::ONE, Quantity::from("0.001"), None);
        diff_and_emit_instruments(&[updated], &mut cached, None, &tx.into());

        match rx
            .try_recv()
            .expect("expected instrument event on margin change")
        {
            DataEvent::Data(Data::Instrument(emitted)) => {
                assert_eq!(emitted.margin_init(), Decimal::ONE);
            }
            _ => panic!("expected Instrument event"),
        }
    }

    #[rstest]
    fn test_emits_on_size_increment_and_min_notional_change() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let id = default_perp().id();

        // size_increment change
        let mut cached = AHashMap::new();
        cached.insert(id, default_perp());
        let bigger_step = perp(Decimal::ZERO, Quantity::from("0.002"), None);
        diff_and_emit_instruments(&[bigger_step], &mut cached, None, &tx.clone().into());
        assert!(rx.try_recv().is_ok(), "size_increment change should emit");

        // min_notional change
        let mut cached = AHashMap::new();
        cached.insert(id, default_perp());
        let with_min = perp(
            Decimal::ZERO,
            Quantity::from("0.001"),
            Some(Money::new(5.0, Currency::USDT())),
        );
        diff_and_emit_instruments(&[with_min], &mut cached, None, &tx.into());
        assert!(rx.try_recv().is_ok(), "min_notional change should emit");
    }

    #[rstest]
    fn test_subscription_gating_updates_cache_but_only_emits_for_subscribed() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let id = default_perp().id();

        // Not subscribed: cache still updates, but no event.
        let empty_subs = AHashSet::new();
        let mut cached = AHashMap::new();
        cached.insert(id, default_perp());
        let updated = perp(Decimal::ONE, Quantity::from("0.001"), None);

        diff_and_emit_instruments(
            &[updated],
            &mut cached,
            Some(&empty_subs),
            &tx.clone().into(),
        );

        assert!(rx.try_recv().is_err(), "unsubscribed should not emit");
        assert_eq!(
            cached.get(&id).unwrap().margin_init(),
            Decimal::ONE,
            "cache should update regardless of subscription"
        );

        // Subscribed: emits.
        let mut subs = AHashSet::new();
        subs.insert(id);
        let mut cached = AHashMap::new();
        cached.insert(id, default_perp());
        let updated = perp(Decimal::ONE, Quantity::from("0.001"), None);

        diff_and_emit_instruments(&[updated], &mut cached, Some(&subs), &tx.into());

        assert!(rx.try_recv().is_ok(), "subscribed should emit");
    }
}
