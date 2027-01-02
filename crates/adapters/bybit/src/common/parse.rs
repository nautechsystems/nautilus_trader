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

//! Conversion functions that translate Bybit API schemas into Nautilus instruments.

use std::{convert::TryFrom, str::FromStr};

use anyhow::Context;
use indexmap::IndexMap;
pub use nautilus_core::serialization::{
    deserialize_decimal_or_zero, deserialize_optional_decimal_or_zero,
    deserialize_optional_decimal_str, deserialize_string_to_u8,
};
use serde::{Deserialize, de::Error};

/// Serde adapter for Bybit `ON`/`OFF` string fields that represent booleans.
///
/// Use as `#[serde(with = "on_off_bool")]`. Unknown values deserialize as an
/// error rather than silently coercing, so field renames surface rather than
/// decoding to the wrong value.
pub mod on_off_bool {
    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    pub fn serialize<S: Serializer>(value: &bool, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(if *value { "ON" } else { "OFF" })
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
        let raw = String::deserialize(d)?;
        match raw.as_str() {
            "ON" => Ok(true),
            "OFF" => Ok(false),
            other => Err(D::Error::custom(format!(
                "expected 'ON' or 'OFF', received {other:?}"
            ))),
        }
    }
}

/// Serde adapter that accepts `readOnly` as either a bool or `0`/`1` integer.
///
/// Bybit returns `readOnly` as a bool on `/v5/user/list-sub-apikeys` and as an
/// integer on `/v5/user/query-api` and the two update endpoints. Deserializing
/// through this module keeps the Rust field a plain `bool` across all DTOs.
pub mod bool_or_int {
    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    pub fn serialize<S: Serializer>(value: &bool, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_bool(*value)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum BoolOrInt {
            Bool(bool),
            Int(i64),
        }

        match BoolOrInt::deserialize(d)? {
            BoolOrInt::Bool(b) => Ok(b),
            BoolOrInt::Int(0) => Ok(false),
            BoolOrInt::Int(1) => Ok(true),
            BoolOrInt::Int(n) => Err(D::Error::custom(format!(
                "expected bool or 0/1, received {n}"
            ))),
        }
    }
}

/// Deserializes an integer from either a JSON integer or base-10 integer string.
///
/// Bybit responses can encode the same integer field in both forms.
pub(crate) fn deserialize_int_or_string<'de, T, D>(d: D) -> Result<T, D::Error>
where
    T: serde::Deserialize<'de> + std::str::FromStr,
    T::Err: std::fmt::Display,
    D: serde::Deserializer<'de>,
{
    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum IntOrString<T> {
        Int(T),
        Str(String),
    }

    match IntOrString::<T>::deserialize(d)? {
        IntOrString::Int(value) => Ok(value),
        IntOrString::Str(value) => value.parse().map_err(|e| {
            D::Error::custom(format!(
                "expected {}, received {value:?}: {e}",
                std::any::type_name::<T>()
            ))
        }),
    }
}

/// Deserializes an `i32` from either a JSON integer or base-10 integer string.
///
/// Bybit order responses can encode `smpGroup` in both forms.
pub(crate) fn deserialize_i32_or_string<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<i32, D::Error> {
    deserialize_int_or_string(d)
}

/// Deserializes an `i64` from either a JSON integer or base-10 integer string.
///
/// Bybit position responses can encode `riskId` in both forms.
pub(crate) fn deserialize_i64_or_string<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<i64, D::Error> {
    deserialize_int_or_string(d)
}

/// Deserializes an optional [`BybitSymbolType`], treating an empty string as `None`.
///
/// Bybit sends `symbolType: ""` for regular symbols, which would otherwise decode as
/// [`BybitSymbolType::Other`].
pub(crate) fn deserialize_optional_symbol_type<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<BybitSymbolType>, D::Error> {
    let Some(value) = Option::<String>::deserialize(d)?.filter(|value| !value.is_empty()) else {
        return Ok(None);
    };

    BybitSymbolType::deserialize(serde::de::IntoDeserializer::<D::Error>::into_deserializer(
        value,
    ))
    .map(Some)
}

pub(crate) fn deserialize_optional_market_unit<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<BybitMarketUnit>, D::Error> {
    Ok(Option::<String>::deserialize(d)?.and_then(|value| {
        BybitMarketUnit::deserialize(serde::de::IntoDeserializer::<D::Error>::into_deserializer(
            value,
        ))
        .ok()
    }))
}

/// Round-trips `Option<bool>` as `0`/`1` integers for Bybit request bodies
/// that advertise `readOnly` as an integer on the wire.
pub mod opt_bool_as_int {
    use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error};

    pub fn serialize<S: Serializer>(value: &Option<bool>, s: S) -> Result<S::Ok, S::Error> {
        value.map(i32::from).serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<bool>, D::Error> {
        match Option::<i32>::deserialize(d)? {
            None => Ok(None),
            Some(0) => Ok(Some(false)),
            Some(1) => Ok(Some(true)),
            Some(n) => Err(D::Error::custom(format!("expected 0 or 1, received {n}"))),
        }
    }
}

/// Serde adapter that treats the masked secret literal (`"******"`) and empty
/// strings as `None`, preserving real values as `Some`.
///
/// Bybit responses never expose a usable secret: `list-sub-apikeys` returns
/// `"******"`, while the update endpoints return `""`. Surfacing `Option<String>`
/// keeps callers from accidentally treating the sentinel as a real credential.
pub mod masked_secret {
    use nautilus_core::string::secret::SecretString;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<S: Serializer>(value: &Option<SecretString>, s: S) -> Result<S::Ok, S::Error> {
        match value {
            Some(v) => v.serialize(s),
            None => "".serialize(s),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<SecretString>, D::Error> {
        let raw = Option::<String>::deserialize(d)?;
        Ok(match raw.as_deref() {
            None | Some("" | "******") => None,
            Some(_) => raw.map(SecretString::from),
        })
    }
}
use nautilus_core::{
    Params, UUID4,
    correctness::check_valid_string_utf8,
    datetime::{NANOSECONDS_IN_MILLISECOND, nanos_to_millis as nanos_to_millis_u64},
    nanos::UnixNanos,
    serialization::decimal,
};
use nautilus_model::{
    data::{
        Bar, BarType, BookOrder, FundingRateUpdate, OrderBookDelta, OrderBookDeltas, TradeTick,
    },
    enums::{
        AccountType, AggregationSource, AggressorSide, AssetClass, BarAggregation, BookAction,
        ExerciseStyle, LiquiditySide, OptionKind, OrderSide, OrderStatus, OrderType, PositionSide,
        PriceType, RecordFlag, SettlementType, TimeInForce, TriggerType,
    },
    events::account::state::AccountState,
    identifiers::{
        AccountId, ClientOrderId, InstrumentId, PositionId, Symbol, TradeId, VenueOrderId,
    },
    instruments::{
        Instrument, any::InstrumentAny, crypto_future::CryptoFuture, crypto_option::CryptoOption,
        crypto_perpetual::CryptoPerpetual, currency_pair::CurrencyPair,
        perpetual_contract::PerpetualContract, tokenized_asset::TokenizedAsset,
    },
    reports::{FillReport, OrderStatusReport, PositionStatusReport},
    types::{
        AccountBalance, Currency, MarginBalance, Money, Price, QUANTITY_MAX, Quantity,
        fixed::FIXED_PRECISION,
    },
};
use rust_decimal::Decimal;
use ustr::Ustr;

use crate::{
    common::{
        enums::{
            BybitBboSideType, BybitContractType, BybitKlineInterval, BybitMarginAction,
            BybitMarginTrading, BybitMarketUnit, BybitOptionType, BybitOrderFilter, BybitOrderSide,
            BybitOrderSmpType, BybitOrderStatus, BybitOrderType, BybitPositionIdx,
            BybitPositionMode, BybitPositionSide, BybitProductType, BybitStopOrderType,
            BybitSymbolType, BybitTimeInForce, BybitTpSlMode, BybitTriggerDirection,
            BybitTriggerType,
        },
        instruments::option_price_metadata,
        symbol::BybitSymbol,
    },
    http::{
        models::{
            BybitExecution, BybitFunding, BybitInstrumentInverse, BybitInstrumentLinear,
            BybitInstrumentOption, BybitInstrumentSpot, BybitKline, BybitOrderbookResult,
            BybitPosition, BybitTrade, BybitWalletBalance,
        },
        query::BybitNativeTpSlParams,
    },
    websocket::parse::parse_millis_i64,
};

pub(crate) const INSTRUMENT_TAGS_KEY: &str = "tags";

const BYBIT_HOUR_INTERVALS: &[u64] = &[1, 2, 4, 6, 12];

const BYBIT_POST_ONLY_REJECT_REASON: &str = "EC_PostOnlyWillTakeLiquidity";

/// Returns whether a Bybit rejection reason indicates a post-only order that
/// would have taken liquidity (crossed the book).
#[must_use]
pub fn bybit_rejection_due_post_only(reason: &str) -> bool {
    reason.contains(BYBIT_POST_ONLY_REJECT_REASON)
}

/// Extracts the raw symbol from a Bybit symbol by removing the product type suffix.
#[must_use]
pub fn extract_raw_symbol(symbol: &str) -> &str {
    symbol.rsplit_once('-').map_or(symbol, |(prefix, _)| prefix)
}

/// Extracts the base coin from a Bybit option symbol.
///
/// For example, `"BTC-27MAR26-70000-P"` returns `"BTC"`.
#[must_use]
pub fn extract_base_coin(symbol: &str) -> &str {
    symbol.split_once('-').map_or(symbol, |(base, _)| base)
}

/// Constructs a full Bybit symbol from a raw symbol and product type.
///
/// Returns a `Ustr` for efficient string interning and comparisons.
#[must_use]
pub fn make_bybit_symbol<S: AsRef<str>>(raw_symbol: S, product_type: BybitProductType) -> Ustr {
    let raw = raw_symbol.as_ref();
    Ustr::from(&format!("{raw}{}", product_type.suffix()))
}

/// Converts a Bybit kline interval string to a Nautilus bar aggregation and step.
///
/// Bybit interval strings: 1, 3, 5, 15, 30, 60, 120, 240, 360, 720 (minutes/hours), D, W, M
#[must_use]
pub fn bybit_interval_to_bar_spec(interval: &str) -> Option<(usize, BarAggregation)> {
    match interval {
        "1" => Some((1, BarAggregation::Minute)),
        "3" => Some((3, BarAggregation::Minute)),
        "5" => Some((5, BarAggregation::Minute)),
        "15" => Some((15, BarAggregation::Minute)),
        "30" => Some((30, BarAggregation::Minute)),
        "60" => Some((1, BarAggregation::Hour)),
        "120" => Some((2, BarAggregation::Hour)),
        "240" => Some((4, BarAggregation::Hour)),
        "360" => Some((6, BarAggregation::Hour)),
        "720" => Some((12, BarAggregation::Hour)),
        "D" => Some((1, BarAggregation::Day)),
        "W" => Some((1, BarAggregation::Week)),
        "M" => Some((1, BarAggregation::Month)),
        _ => None,
    }
}

pub(crate) fn ensure_supported_historical_bar_price_type(bar_type: BarType) -> anyhow::Result<()> {
    let price_type = bar_type.spec().price_type;
    anyhow::ensure!(
        price_type == PriceType::Last,
        "Bybit historical candles do not support {price_type} bars"
    );
    Ok(())
}

pub(crate) fn live_bar_type_to_bybit_interval(
    bar_type: BarType,
    socket_product: Option<BybitProductType>,
) -> anyhow::Result<BybitKlineInterval> {
    let symbol = bar_type.instrument_id().symbol;
    anyhow::ensure!(
        socket_product != Some(BybitProductType::Option)
            && BybitProductType::from_suffix(symbol.as_str()) != Some(BybitProductType::Option),
        "Bybit does not support kline/bar data for options"
    );

    let spec = bar_type.spec();
    anyhow::ensure!(
        spec.price_type == PriceType::Last,
        "Invalid bar type: Bybit bars only support LAST price type, received {}",
        spec.price_type
    );

    let source = bar_type.aggregation_source();
    anyhow::ensure!(
        source == AggregationSource::External,
        "Invalid bar type: Bybit bars only support EXTERNAL aggregation source, received {source}"
    );

    bar_spec_to_bybit_interval(spec.aggregation, spec.step.get() as u64)
}

/// Converts a Nautilus bar aggregation and step to a Bybit kline interval.
///
/// Bybit supported intervals: 1, 3, 5, 15, 30, 60, 120, 240, 360, 720 (minutes), D, W, M
///
/// # Errors
///
/// Returns an error if the aggregation type or step is not supported by Bybit.
pub fn bar_spec_to_bybit_interval(
    aggregation: BarAggregation,
    step: u64,
) -> anyhow::Result<BybitKlineInterval> {
    match aggregation {
        BarAggregation::Minute => match step {
            1 => Ok(BybitKlineInterval::Minute1),
            3 => Ok(BybitKlineInterval::Minute3),
            5 => Ok(BybitKlineInterval::Minute5),
            15 => Ok(BybitKlineInterval::Minute15),
            30 => Ok(BybitKlineInterval::Minute30),
            _ => anyhow::bail!(
                "Bybit only supports minute intervals 1, 3, 5, 15, 30 (use HOUR for >= 60)"
            ),
        },
        BarAggregation::Hour => match step {
            1 => Ok(BybitKlineInterval::Hour1),
            2 => Ok(BybitKlineInterval::Hour2),
            4 => Ok(BybitKlineInterval::Hour4),
            6 => Ok(BybitKlineInterval::Hour6),
            12 => Ok(BybitKlineInterval::Hour12),
            _ => anyhow::bail!(
                "Bybit only supports the following hour intervals: {BYBIT_HOUR_INTERVALS:?}"
            ),
        },
        BarAggregation::Day => {
            if step != 1 {
                anyhow::bail!("Bybit only supports 1 DAY interval bars");
            }
            Ok(BybitKlineInterval::Day1)
        }
        BarAggregation::Week => {
            if step != 1 {
                anyhow::bail!("Bybit only supports 1 WEEK interval bars");
            }
            Ok(BybitKlineInterval::Week1)
        }
        BarAggregation::Month => {
            if step != 1 {
                anyhow::bail!("Bybit only supports 1 MONTH interval bars");
            }
            Ok(BybitKlineInterval::Month1)
        }
        _ => {
            anyhow::bail!("Bybit does not support {aggregation:?} bars");
        }
    }
}

fn default_margin() -> Decimal {
    Decimal::new(1, 1)
}

/// Parses a spot instrument definition returned by Bybit into a Nautilus currency pair, or a
/// tokenized asset for tokenized real-world assets (such as xStocks).
///
/// # Errors
///
/// Returns an error if the instrument definition is invalid.
pub fn parse_spot_instrument(
    definition: &BybitInstrumentSpot,
    ts_event: UnixNanos,
    ts_init: UnixNanos,
) -> anyhow::Result<InstrumentAny> {
    let base_currency = parse_instrument_currency(definition.base_coin.as_str(), "baseCoin")?;
    let quote_currency = parse_instrument_currency(definition.quote_coin.as_str(), "quoteCoin")?;

    let symbol = BybitSymbol::new(format!("{}-SPOT", definition.symbol))?;
    let instrument_id = symbol.to_instrument_id();
    let raw_symbol = Symbol::new_checked(symbol.raw_symbol())?;

    let price_increment = parse_price(&definition.price_filter.tick_size, "priceFilter.tickSize")?;
    let size_increment = parse_quantity(
        &definition.lot_size_filter.base_precision,
        "lotSizeFilter.basePrecision",
    )?;
    let lot_size = Some(size_increment);
    let max_quantity = parse_max_quantity(
        &definition.lot_size_filter.max_order_qty,
        "lotSizeFilter.maxOrderQty",
    )?;
    let min_quantity = Some(parse_quantity(
        &definition.lot_size_filter.min_order_qty,
        "lotSizeFilter.minOrderQty",
    )?);
    let min_notional = Some(Money::from_decimal(
        parse_decimal(
            &definition.lot_size_filter.min_order_amt,
            "lotSizeFilter.minOrderAmt",
        )?,
        quote_currency,
    )?);

    let margin_trading_supported = matches!(
        definition.margin_trading,
        BybitMarginTrading::Both | BybitMarginTrading::UtaOnly
    );

    let mut info = build_instrument_info(
        definition.symbol_type,
        definition.xstock_multiplier.as_deref(),
        None,
        None,
        None,
    )
    .unwrap_or_default();
    info.insert(
        "margin_trading".to_string(),
        serde_json::Value::Bool(margin_trading_supported),
    );
    let info = Params::new(info);

    let asset_class = definition
        .symbol_type
        .map_or(AssetClass::Cryptocurrency, AssetClass::from);

    if asset_class != AssetClass::Cryptocurrency {
        // `xstockMultiplier` converts token to stock price, not contract size, so it stays in
        // `info` and the instrument multiplier remains 1
        let instrument = TokenizedAsset::builder()
            .instrument_id(instrument_id)
            .raw_symbol(raw_symbol)
            .asset_class(asset_class)
            .base_currency(base_currency)
            .quote_currency(quote_currency)
            .price_precision(price_increment.precision)
            .size_precision(size_increment.precision)
            .price_increment(price_increment)
            .size_increment(size_increment)
            .maybe_lot_size(lot_size)
            .maybe_max_quantity(max_quantity)
            .maybe_min_quantity(min_quantity)
            .maybe_min_notional(min_notional)
            .margin_init(default_margin())
            .margin_maint(default_margin())
            .info(info)
            .ts_event(ts_event)
            .ts_init(ts_init)
            .build()?;
        return Ok(InstrumentAny::TokenizedAsset(instrument));
    }

    let instrument = CurrencyPair::builder()
        .instrument_id(instrument_id)
        .raw_symbol(raw_symbol)
        .base_currency(base_currency)
        .quote_currency(quote_currency)
        .price_precision(price_increment.precision)
        .size_precision(size_increment.precision)
        .price_increment(price_increment)
        .size_increment(size_increment)
        .maybe_lot_size(lot_size)
        .maybe_max_quantity(max_quantity)
        .maybe_min_quantity(min_quantity)
        .maybe_min_notional(min_notional)
        .margin_init(default_margin())
        .margin_maint(default_margin())
        .info(info)
        .ts_event(ts_event)
        .ts_init(ts_init)
        .build()?;

    Ok(InstrumentAny::CurrencyPair(instrument))
}

/// Parses a linear contract definition (perpetual or dated future) into a Nautilus instrument.
///
/// # Errors
///
/// Returns an error if the instrument definition is invalid.
pub fn parse_linear_instrument(
    definition: &BybitInstrumentLinear,
    ts_event: UnixNanos,
    ts_init: UnixNanos,
) -> anyhow::Result<InstrumentAny> {
    let base_currency = parse_instrument_currency(definition.base_coin.as_str(), "baseCoin")?;
    let quote_currency = parse_instrument_currency(definition.quote_coin.as_str(), "quoteCoin")?;
    let settlement_currency = resolve_settlement_currency(
        definition.settle_coin.as_str(),
        base_currency,
        quote_currency,
    )?;

    let symbol = BybitSymbol::new(format!("{}-LINEAR", definition.symbol))?;
    let instrument_id = symbol.to_instrument_id();
    let raw_symbol = Symbol::new_checked(symbol.raw_symbol())?;

    let price_increment = parse_price(&definition.price_filter.tick_size, "priceFilter.tickSize")?;
    let size_increment = parse_quantity(
        &definition.lot_size_filter.qty_step,
        "lotSizeFilter.qtyStep",
    )?;
    let lot_size = Some(size_increment);
    let max_quantity = parse_max_quantity(
        &definition.lot_size_filter.max_order_qty,
        "lotSizeFilter.maxOrderQty",
    )?;
    let min_quantity = Some(parse_quantity(
        &definition.lot_size_filter.min_order_qty,
        "lotSizeFilter.minOrderQty",
    )?);
    let max_price = Some(parse_price(
        &definition.price_filter.max_price,
        "priceFilter.maxPrice",
    )?);
    let min_price = Some(parse_price(
        &definition.price_filter.min_price,
        "priceFilter.minPrice",
    )?);
    let min_notional = parse_optional_notional(
        definition.lot_size_filter.min_notional_value.as_deref(),
        quote_currency,
        "lotSizeFilter.minNotionalValue",
    )?;

    let info = build_instrument_info(
        definition.symbol_type,
        None,
        definition.full_name.as_deref(),
        definition.market_region.as_deref(),
        definition.tags.as_deref(),
    )
    .map(Params::new);

    let asset_class = definition
        .symbol_type
        .map_or(AssetClass::Cryptocurrency, AssetClass::from);

    match definition.contract_type {
        BybitContractType::LinearPerpetual if asset_class != AssetClass::Cryptocurrency => {
            // Bybit leaves `underlyingTicker` empty for commodity and forex
            let underlying = definition
                .underlying_ticker
                .as_deref()
                .unwrap_or(definition.base_coin.as_str());

            let instrument = PerpetualContract::builder()
                .instrument_id(instrument_id)
                .raw_symbol(raw_symbol)
                .underlying(Ustr::from(underlying))
                .asset_class(asset_class)
                .quote_currency(quote_currency)
                .settlement_currency(settlement_currency)
                .is_inverse(false)
                .price_precision(price_increment.precision)
                .size_precision(size_increment.precision)
                .price_increment(price_increment)
                .size_increment(size_increment)
                .maybe_lot_size(lot_size)
                .maybe_max_quantity(max_quantity)
                .maybe_min_quantity(min_quantity)
                .maybe_min_notional(min_notional)
                .maybe_max_price(max_price)
                .maybe_min_price(min_price)
                .margin_init(default_margin())
                .margin_maint(default_margin())
                .maybe_info(info)
                .ts_event(ts_event)
                .ts_init(ts_init)
                .build()?;
            Ok(InstrumentAny::PerpetualContract(instrument))
        }
        BybitContractType::LinearPerpetual => {
            let instrument = CryptoPerpetual::builder()
                .instrument_id(instrument_id)
                .raw_symbol(raw_symbol)
                .base_currency(base_currency)
                .quote_currency(quote_currency)
                .settlement_currency(settlement_currency)
                .is_inverse(false)
                .price_precision(price_increment.precision)
                .size_precision(size_increment.precision)
                .price_increment(price_increment)
                .size_increment(size_increment)
                .maybe_lot_size(lot_size)
                .maybe_max_quantity(max_quantity)
                .maybe_min_quantity(min_quantity)
                .maybe_min_notional(min_notional)
                .maybe_max_price(max_price)
                .maybe_min_price(min_price)
                .margin_init(default_margin())
                .margin_maint(default_margin())
                .maybe_info(info)
                .ts_event(ts_event)
                .ts_init(ts_init)
                .build()?;
            Ok(InstrumentAny::CryptoPerpetual(instrument))
        }
        BybitContractType::LinearFutures => {
            let activation_ns = parse_millis_timestamp(&definition.launch_time, "launchTime")?;
            let expiration_ns = parse_millis_timestamp(&definition.delivery_time, "deliveryTime")?;
            let instrument = CryptoFuture::builder()
                .instrument_id(instrument_id)
                .raw_symbol(raw_symbol)
                .underlying(base_currency)
                .quote_currency(quote_currency)
                .settlement_currency(settlement_currency)
                .is_inverse(false)
                .activation_ns(activation_ns)
                .expiration_ns(expiration_ns)
                .price_precision(price_increment.precision)
                .size_precision(size_increment.precision)
                .price_increment(price_increment)
                .size_increment(size_increment)
                .maybe_lot_size(lot_size)
                .maybe_max_quantity(max_quantity)
                .maybe_min_quantity(min_quantity)
                .maybe_min_notional(min_notional)
                .maybe_max_price(max_price)
                .maybe_min_price(min_price)
                .margin_init(default_margin())
                .margin_maint(default_margin())
                .maybe_info(info)
                .ts_event(ts_event)
                .ts_init(ts_init)
                .build()?;
            Ok(InstrumentAny::CryptoFuture(instrument))
        }
        other => Err(anyhow::anyhow!(
            "unsupported linear contract variant: {other:?}"
        )),
    }
}

/// Parses Bybit's `minNotionalValue` string (when present) into a `Money` value
/// denominated in the instrument's quote currency. Returns `Ok(None)` if the
/// field is absent or an empty string.
fn parse_optional_notional(
    raw: Option<&str>,
    currency: Currency,
    field: &str,
) -> anyhow::Result<Option<Money>> {
    let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };

    let amount = decimal::parse(s).with_context(|| format!("invalid {field}: {s:?}"))?;
    let notional = Money::from_decimal(amount, currency)?;
    anyhow::ensure!(notional.is_positive(), "{field} must be positive, was {s}");

    Ok(Some(notional))
}

/// Parses an inverse contract definition into a Nautilus instrument.
///
/// # Errors
///
/// Returns an error if the instrument definition is invalid.
pub fn parse_inverse_instrument(
    definition: &BybitInstrumentInverse,
    ts_event: UnixNanos,
    ts_init: UnixNanos,
) -> anyhow::Result<InstrumentAny> {
    let base_currency = parse_instrument_currency(definition.base_coin.as_str(), "baseCoin")?;
    let quote_currency = parse_instrument_currency(definition.quote_coin.as_str(), "quoteCoin")?;
    let settlement_currency = resolve_settlement_currency(
        definition.settle_coin.as_str(),
        base_currency,
        quote_currency,
    )?;

    let symbol = BybitSymbol::new(format!("{}-INVERSE", definition.symbol))?;
    let instrument_id = symbol.to_instrument_id();
    let raw_symbol = Symbol::new_checked(symbol.raw_symbol())?;

    let price_increment = parse_price(&definition.price_filter.tick_size, "priceFilter.tickSize")?;
    let size_increment = parse_quantity(
        &definition.lot_size_filter.qty_step,
        "lotSizeFilter.qtyStep",
    )?;
    let lot_size = Some(size_increment);
    let max_quantity = parse_max_quantity(
        &definition.lot_size_filter.max_order_qty,
        "lotSizeFilter.maxOrderQty",
    )?;
    let min_quantity = Some(parse_quantity(
        &definition.lot_size_filter.min_order_qty,
        "lotSizeFilter.minOrderQty",
    )?);
    let max_price = Some(parse_price(
        &definition.price_filter.max_price,
        "priceFilter.maxPrice",
    )?);
    let min_price = Some(parse_price(
        &definition.price_filter.min_price,
        "priceFilter.minPrice",
    )?);
    let min_notional = parse_optional_notional(
        definition.lot_size_filter.min_notional_value.as_deref(),
        quote_currency,
        "lotSizeFilter.minNotionalValue",
    )?;

    let info = build_instrument_info(
        definition.symbol_type,
        None,
        None,
        None,
        definition.tags.as_deref(),
    )
    .map(Params::new);

    match definition.contract_type {
        BybitContractType::InversePerpetual => {
            let instrument = CryptoPerpetual::builder()
                .instrument_id(instrument_id)
                .raw_symbol(raw_symbol)
                .base_currency(base_currency)
                .quote_currency(quote_currency)
                .settlement_currency(settlement_currency)
                .is_inverse(true)
                .price_precision(price_increment.precision)
                .size_precision(size_increment.precision)
                .price_increment(price_increment)
                .size_increment(size_increment)
                .maybe_lot_size(lot_size)
                .maybe_max_quantity(max_quantity)
                .maybe_min_quantity(min_quantity)
                .maybe_min_notional(min_notional)
                .maybe_max_price(max_price)
                .maybe_min_price(min_price)
                .margin_init(default_margin())
                .margin_maint(default_margin())
                .maybe_info(info)
                .ts_event(ts_event)
                .ts_init(ts_init)
                .build()?;
            Ok(InstrumentAny::CryptoPerpetual(instrument))
        }
        BybitContractType::InverseFutures => {
            let activation_ns = parse_millis_timestamp(&definition.launch_time, "launchTime")?;
            let expiration_ns = parse_millis_timestamp(&definition.delivery_time, "deliveryTime")?;
            let instrument = CryptoFuture::builder()
                .instrument_id(instrument_id)
                .raw_symbol(raw_symbol)
                .underlying(base_currency)
                .quote_currency(quote_currency)
                .settlement_currency(settlement_currency)
                .is_inverse(true)
                .activation_ns(activation_ns)
                .expiration_ns(expiration_ns)
                .price_precision(price_increment.precision)
                .size_precision(size_increment.precision)
                .price_increment(price_increment)
                .size_increment(size_increment)
                .maybe_lot_size(lot_size)
                .maybe_max_quantity(max_quantity)
                .maybe_min_quantity(min_quantity)
                .maybe_min_notional(min_notional)
                .maybe_max_price(max_price)
                .maybe_min_price(min_price)
                .margin_init(default_margin())
                .margin_maint(default_margin())
                .maybe_info(info)
                .ts_event(ts_event)
                .ts_init(ts_init)
                .build()?;
            Ok(InstrumentAny::CryptoFuture(instrument))
        }
        other => Err(anyhow::anyhow!(
            "unsupported inverse contract variant: {other:?}"
        )),
    }
}

fn build_instrument_info(
    symbol_type: Option<BybitSymbolType>,
    xstock_multiplier: Option<&str>,
    full_name: Option<&str>,
    market_region: Option<&str>,
    tags: Option<&[String]>,
) -> Option<IndexMap<String, serde_json::Value>> {
    let mut info = IndexMap::new();
    if let Some(symbol_type) = symbol_type
        && let Some(value) = symbol_type.as_str()
    {
        info.insert(
            "symbol_type".to_string(),
            serde_json::Value::String(value.to_string()),
        );

        if symbol_type == BybitSymbolType::Xstocks
            && let Some(multiplier) = xstock_multiplier.filter(|value| !value.is_empty())
        {
            info.insert(
                "xstock_multiplier".to_string(),
                serde_json::Value::String(multiplier.to_string()),
            );
        }

        for (key, value) in [("full_name", full_name), ("market_region", market_region)] {
            if let Some(value) = value {
                info.insert(
                    key.to_string(),
                    serde_json::Value::String(value.to_string()),
                );
            }
        }
    }

    if let Some(tags) = tags {
        let value = serde_json::json!(tags);
        info.insert(INSTRUMENT_TAGS_KEY.to_string(), value);
    }

    (!info.is_empty()).then_some(info)
}

/// Parses a Bybit option contract definition into a Nautilus [`CryptoOption`].
///
/// # Errors
///
/// Returns an error if the definition is invalid or cannot be represented exactly.
pub fn parse_option_instrument(
    definition: &BybitInstrumentOption,
    ts_event: UnixNanos,
    ts_init: UnixNanos,
) -> anyhow::Result<InstrumentAny> {
    let symbol = BybitSymbol::new(format!("{}-OPTION", definition.symbol))?;
    let instrument_id = symbol.to_instrument_id();
    let raw_symbol = Symbol::new_checked(symbol.raw_symbol())?;
    let underlying = parse_instrument_currency(definition.base_coin.as_str(), "baseCoin")?;
    let strike_currency = parse_instrument_currency(definition.quote_coin.as_str(), "quoteCoin")?;
    let settlement_currency =
        parse_instrument_currency(definition.settle_coin.as_str(), "settleCoin")?;
    // Bybit Options are linear contracts - they are margined and settled in stablecoins
    let is_inverse = false;

    let filter = &definition.price_filter;
    let scalar_increment = parse_price(&filter.scalar.tick_size, "priceFilter.tickSize")?;
    let steps = filter.tick_size_step.as_deref().unwrap_or_default();
    let (price_increment, info) = option_price_metadata(scalar_increment, steps)?;
    let max_price = parse_price(&filter.scalar.max_price, "priceFilter.maxPrice")?;
    let min_price = parse_price(&filter.scalar.min_price, "priceFilter.minPrice")?;
    let lot_size = parse_quantity(
        &definition.lot_size_filter.qty_step,
        "lotSizeFilter.qtyStep",
    )?;
    let max_quantity = parse_max_quantity(
        &definition.lot_size_filter.max_order_qty,
        "lotSizeFilter.maxOrderQty",
    )?;
    let min_quantity = Some(parse_quantity(
        &definition.lot_size_filter.min_order_qty,
        "lotSizeFilter.minOrderQty",
    )?);

    let option_kind = match definition.options_type {
        BybitOptionType::Call => OptionKind::Call,
        BybitOptionType::Put => OptionKind::Put,
    };

    let strike_price = extract_strike_from_symbol(&definition.symbol)?;
    let activation_ns = parse_millis_timestamp(&definition.launch_time, "launchTime")?;
    let expiration_ns = parse_millis_timestamp(&definition.delivery_time, "deliveryTime")?;

    let instrument = CryptoOption::builder()
        .instrument_id(instrument_id)
        .raw_symbol(raw_symbol)
        .underlying(underlying)
        .strike_currency(strike_currency)
        .quote_currency(settlement_currency)
        .settlement_currency(settlement_currency)
        .is_inverse(is_inverse)
        .option_kind(option_kind)
        .strike_price(strike_price)
        .activation_ns(activation_ns)
        .expiration_ns(expiration_ns)
        .price_precision(price_increment.precision)
        .size_precision(lot_size.precision)
        .price_increment(price_increment)
        // Lot size represents size increment.
        .size_increment(lot_size)
        .multiplier(Quantity::from(1_u32))
        .lot_size(lot_size)
        .maybe_max_quantity(max_quantity)
        .maybe_min_quantity(min_quantity)
        .max_price(max_price)
        .min_price(min_price)
        // Fixed by the Bybit contract specification; the payload carries neither
        .exercise_style(ExerciseStyle::European)
        .settlement_type(SettlementType::Cash)
        .maybe_info(info)
        .ts_event(ts_event)
        .ts_init(ts_init)
        .build()?;

    Ok(InstrumentAny::CryptoOption(instrument))
}

/// Parses a REST trade payload into a [`TradeTick`].
pub fn parse_trade_tick(
    trade: &BybitTrade,
    instrument: &InstrumentAny,
    ts_init: Option<UnixNanos>,
) -> anyhow::Result<TradeTick> {
    let price = parse_instrument_price(&trade.price, instrument, "trade.price")?;
    let size =
        parse_quantity_with_precision(&trade.size, instrument.size_precision(), "trade.size")?;
    let aggressor: AggressorSide = trade.side.into();
    let trade_id = TradeId::new_checked(trade.exec_id.as_str())
        .context("invalid exec_id in Bybit trade payload")?;
    let ts_event = parse_millis_timestamp(&trade.time, "trade.time")?;
    let ts_init = ts_init.unwrap_or(ts_event);

    TradeTick::new_checked(
        instrument.id(),
        price,
        size,
        aggressor,
        trade_id,
        ts_event,
        ts_init,
    )
    .context("failed to construct TradeTick from Bybit trade payload")
}

/// Parses a REST funding payload into a [`FundingRateUpdate`].
pub fn parse_funding_rate(
    funding: &BybitFunding,
    instrument: &InstrumentAny,
    interval_millis: Option<i64>,
) -> anyhow::Result<FundingRateUpdate> {
    let rate = parse_decimal(&funding.funding_rate, "funding.rate")?;
    let ts_event = parse_millis_timestamp(&funding.funding_rate_timestamp, "funding.timestamp")?;
    let interval = interval_millis
        .map(|ms| u16::try_from(ms / 60_000).context("interval milliseconds out of bounds"))
        .transpose()?;

    Ok(FundingRateUpdate::new(
        instrument.id(),
        rate,
        interval,
        None, // next_funding_ns not provided with historical funding rates
        ts_event,
        ts_event,
    ))
}

/// Parses an order book response into [`OrderBookDeltas`].
pub fn parse_orderbook(
    result: &BybitOrderbookResult,
    instrument: &InstrumentAny,
    ts_init: Option<UnixNanos>,
) -> anyhow::Result<OrderBookDeltas> {
    let ts_event = parse_millis_i64(result.ts, "orderbook.timestamp")?;
    let ts_init = ts_init.unwrap_or(ts_event);

    let instrument_id = instrument.id();
    let price_precision = instrument.price_precision();
    let size_precision = instrument.size_precision();
    let exact_price = matches!(instrument, InstrumentAny::CryptoOption(_));
    let update_id = u64::try_from(result.u)
        .context("received negative update id in Bybit order book message")?;
    let sequence = u64::try_from(result.seq)
        .context("received negative sequence in Bybit order book message")?;

    let total_levels = result.b.len() + result.a.len();
    let mut deltas = Vec::with_capacity(total_levels + 1);

    let mut clear = OrderBookDelta::clear(instrument_id, sequence, ts_event, ts_init);

    if total_levels == 0 {
        clear.flags |= RecordFlag::F_LAST as u8;
    }
    deltas.push(clear);

    let mut processed = 0_usize;

    let mut push_level = |values: &[String], side: OrderSide| -> anyhow::Result<()> {
        let (price, size) = parse_book_level_with_precision(
            values,
            price_precision,
            size_precision,
            "orderbook",
            exact_price,
        )?;

        processed += 1;
        let mut flags = RecordFlag::F_MBP as u8;

        if processed == total_levels {
            flags |= RecordFlag::F_LAST as u8;
        }

        let order = BookOrder::new(side, price, size, update_id);
        let delta = OrderBookDelta::new_checked(
            instrument_id,
            BookAction::Add,
            order,
            flags,
            sequence,
            ts_event,
            ts_init,
        )
        .context("failed to construct OrderBookDelta from Bybit book level")?;
        deltas.push(delta);
        Ok(())
    };

    for level in &result.b {
        push_level(level, OrderSide::Buy)?;
    }

    for level in &result.a {
        push_level(level, OrderSide::Sell)?;
    }

    OrderBookDeltas::new_checked(instrument_id, deltas)
        .context("failed to assemble OrderBookDeltas from Bybit message")
}

pub fn parse_book_level(
    level: &[String],
    price_precision: u8,
    size_precision: u8,
    label: &str,
) -> anyhow::Result<(Price, Quantity)> {
    parse_book_level_with_precision(level, price_precision, size_precision, label, false)
}

pub(crate) fn parse_book_level_with_precision(
    level: &[String],
    price_precision: u8,
    size_precision: u8,
    label: &str,
    exact_price: bool,
) -> anyhow::Result<(Price, Quantity)> {
    let price_str = level
        .first()
        .ok_or_else(|| anyhow::anyhow!("missing price component in {label} level"))?;
    let size_str = level
        .get(1)
        .ok_or_else(|| anyhow::anyhow!("missing size component in {label} level"))?;

    let price = if exact_price {
        parse_exact_option_price(price_str, price_precision, label)?
    } else {
        parse_price_with_precision(price_str, price_precision, label)?
    };

    let size = parse_quantity_with_precision(size_str, size_precision, label)?;
    Ok((price, size))
}

// panics-doc-ok (transitive via BarSpecification::timedelta)
/// Parses a kline entry into a [`Bar`].
///
/// If `ts_init` is `None`, it defaults to the interval close. When `timestamp_on_close`
/// is `true`, `ts_event` marks the close. Otherwise it marks the open. A one-month
/// kline closes at midnight UTC on the first day of the next month.
///
/// # Errors
///
/// Returns an error if the open time or OHLCV fields fail to parse, the close time
/// overflows, or the high and low do not bound the prices.
///
/// # Panics
///
/// Panics if the aggregation is not time-based or the step overflows the interval arithmetic.
pub fn parse_kline_bar(
    kline: &BybitKline,
    instrument: &InstrumentAny,
    bar_type: BarType,
    timestamp_on_close: bool,
    ts_init: Option<UnixNanos>,
) -> anyhow::Result<Bar> {
    let ts_open = parse_millis_timestamp(&kline.start, "kline.start")?;
    let spec = bar_type.spec();

    let ts_close = if spec.aggregation == BarAggregation::Month && spec.step.get() == 1 {
        let close_ms = BybitKlineInterval::Month1.bar_end_time_ms(ts_open.as_millis() as i64);
        UnixNanos::from_millis_checked(close_ms)
    } else {
        let interval_ns = u64::try_from(spec.timedelta().as_nanos())
            .context("bar interval overflowed the u64 range for nanoseconds")?;
        ts_open
            .as_u64()
            .checked_add(interval_ns)
            .map(UnixNanos::from)
    }
    .context("bar timestamp overflowed when adjusting to close time")?;

    parse_kline_bar_with_timestamps(
        kline,
        instrument,
        bar_type,
        timestamp_on_close,
        ts_open,
        ts_close,
        ts_init,
    )
}

pub(crate) fn parse_kline_bar_with_timestamps(
    kline: &BybitKline,
    instrument: &InstrumentAny,
    bar_type: BarType,
    timestamp_on_close: bool,
    ts_open: UnixNanos,
    ts_close: UnixNanos,
    ts_init: Option<UnixNanos>,
) -> anyhow::Result<Bar> {
    let price_precision = instrument.price_precision();
    let size_precision = instrument.size_precision();

    let open = parse_price_with_precision(&kline.open, price_precision, "kline.open")?;
    let high = parse_price_with_precision(&kline.high, price_precision, "kline.high")?;
    let low = parse_price_with_precision(&kline.low, price_precision, "kline.low")?;
    let close = parse_price_with_precision(&kline.close, price_precision, "kline.close")?;
    let volume = parse_quantity_with_precision(&kline.volume, size_precision, "kline.volume")?;

    let ts_event = if timestamp_on_close {
        ts_close
    } else {
        ts_open
    };

    let ts_init = ts_init.unwrap_or(ts_close);

    Bar::new_checked(bar_type, open, high, low, close, volume, ts_event, ts_init)
        .context("failed to construct Bar from Bybit kline entry")
}

/// Constructs a venue position ID from an instrument and Bybit position index.
///
/// Position index values: 0 = one-way mode, 1 = buy-side hedge, 2 = sell-side hedge.
#[must_use]
pub fn make_venue_position_id(instrument_id: InstrumentId, position_idx: i32) -> PositionId {
    let side = match position_idx {
        0 => "ONEWAY",
        1 => "LONG",
        2 => "SHORT",
        _ => "UNKNOWN",
    };
    PositionId::new(format!("{instrument_id}-{side}"))
}

/// Constructs a venue position ID only for hedge-mode Bybit position indexes.
#[must_use]
pub fn make_hedge_venue_position_id(
    instrument_id: InstrumentId,
    position_idx: i32,
) -> Option<PositionId> {
    match position_idx {
        1 | 2 => Some(make_venue_position_id(instrument_id, position_idx)),
        _ => None,
    }
}

/// Resolves the `positionIdx` to send with an order under a given position mode.
///
/// In hedge mode `positionIdx` identifies the position being affected (1 = long,
/// 2 = short), not the trade direction. A reduce-only sell closes a long position
/// and a reduce-only buy closes a short position. A manual override always wins.
#[must_use]
pub fn resolve_position_idx(
    position_mode: Option<BybitPositionMode>,
    order_side: BybitOrderSide,
    is_reduce_only: bool,
    manual_override: Option<BybitPositionIdx>,
) -> Option<BybitPositionIdx> {
    if manual_override.is_some() {
        return manual_override;
    }

    let mode = position_mode?;
    match mode {
        BybitPositionMode::BothSides => Some(match (order_side, is_reduce_only) {
            (BybitOrderSide::Buy, false) | (BybitOrderSide::Sell, true) => {
                BybitPositionIdx::BuyHedge
            }
            (BybitOrderSide::Sell, false) | (BybitOrderSide::Buy, true) => {
                BybitPositionIdx::SellHedge
            }
            (BybitOrderSide::Unknown, _) => BybitPositionIdx::OneWay,
        }),
        BybitPositionMode::MergedSingle => Some(BybitPositionIdx::OneWay),
    }
}

#[derive(Debug, thiserror::Error)]
#[error(transparent)]
pub(crate) struct BybitFillCommissionError(anyhow::Error);

/// Parses a Bybit execution into a Nautilus `FillReport`.
///
/// # Errors
///
/// Returns an error if:
/// - Required price or quantity fields cannot be parsed.
/// - The execution timestamp cannot be parsed.
/// - Numeric conversions fail.
pub fn parse_fill_report(
    execution: &BybitExecution,
    account_id: AccountId,
    instrument: &InstrumentAny,
    ts_init: UnixNanos,
) -> anyhow::Result<FillReport> {
    let commission = parse_fill_commission(execution).map_err(BybitFillCommissionError)?;
    let instrument_id = instrument.id();
    let venue_order_id = VenueOrderId::new_checked(execution.order_id)
        .context("invalid orderId in Bybit execution payload")?;
    let trade_id = TradeId::new_checked(execution.exec_id.as_str())
        .context("invalid execId in Bybit execution payload")?;

    let order_side = OrderSide::try_from(execution.side)?;

    let last_px = parse_instrument_price(&execution.exec_price, instrument, "execution.execPrice")?;

    let last_qty = parse_quantity_with_precision(
        &execution.exec_qty,
        instrument.size_precision(),
        "execution.execQty",
    )?;

    // Determine liquidity side from is_maker flag
    let liquidity_side = if execution.is_maker {
        LiquiditySide::Maker
    } else {
        LiquiditySide::Taker
    };

    let ts_event = parse_millis_timestamp(&execution.exec_time, "execution.execTime")?;

    // Parse client_order_id if present
    let client_order_id = if execution.order_link_id.is_empty() {
        None
    } else {
        Some(
            ClientOrderId::new_checked(execution.order_link_id)
                .context("invalid orderLinkId in Bybit execution payload")?,
        )
    };

    Ok(FillReport::new(
        account_id,
        instrument_id,
        venue_order_id,
        trade_id,
        order_side,
        last_qty,
        last_px,
        commission,
        liquidity_side,
        client_order_id,
        None, // venue_position_id: execution data lacks position_idx
        ts_event,
        ts_init,
        None, // Will generate a new UUID4
    ))
}

pub(crate) fn parse_fill_commission(execution: &BybitExecution) -> anyhow::Result<Money> {
    parse_execution_commission(&execution.exec_fee, execution.fee_currency.as_str())
}

pub(crate) fn parse_execution_commission(
    exec_fee: &str,
    fee_currency: &str,
) -> anyhow::Result<Money> {
    let fee_decimal: Decimal = exec_fee
        .parse()
        .with_context(|| format!("Failed to parse execFee='{exec_fee}'"))?;
    anyhow::ensure!(
        !fee_currency.is_empty()
            && !fee_currency
                .chars()
                .any(|c| c.is_whitespace() || c.is_control()),
        "Invalid execution.feeCurrency {fee_currency:?}"
    );

    let currency = get_currency(fee_currency);
    Money::from_decimal(fee_decimal, currency)
        .with_context(|| format!("Failed to create commission from execFee='{exec_fee}'"))
}

/// Parses a Bybit position into a Nautilus `PositionStatusReport`.
///
/// # Errors
///
/// Returns an error if:
/// - Position quantity or price fields cannot be parsed.
/// - The position timestamp cannot be parsed.
/// - Numeric conversions fail.
pub fn parse_position_status_report(
    position: &BybitPosition,
    account_id: AccountId,
    instrument: &InstrumentAny,
    ts_init: UnixNanos,
) -> anyhow::Result<PositionStatusReport> {
    let instrument_id = instrument.id();

    let size = parse_quantity_with_precision(
        &position.size,
        instrument.size_precision(),
        "position.size",
    )?;

    // Determine position side and quantity
    let (position_side, quantity) = match position.side {
        BybitPositionSide::Buy => (PositionSide::Long, size),
        BybitPositionSide::Sell => (PositionSide::Short, size),
        BybitPositionSide::Flat => {
            let qty = Quantity::zero(instrument.size_precision());
            (PositionSide::Flat, qty)
        }
    };

    // Parse average entry price
    let avg_px_open = if position.avg_price.is_empty() || position.avg_price == "0" {
        None
    } else {
        Some(Decimal::from_str(&position.avg_price)?)
    };

    // Use ts_init if updatedTime is empty (initial/flat positions)
    let ts_last = if position.updated_time.is_empty() {
        ts_init
    } else {
        parse_millis_timestamp(&position.updated_time, "position.updatedTime")?
    };

    // Bybit ranks open positions 1-5 by ADL priority (5 = next to be deleveraged);
    // 0 means the account has no open position or is flat.
    if position.adl_rank_indicator >= 4 {
        log::warn!(
            "Elevated ADL risk: {} position size={} adl_rank={}",
            instrument_id,
            position.size,
            position.adl_rank_indicator,
        );
    }

    let venue_position_id =
        make_hedge_venue_position_id(instrument_id, position.position_idx as i32);

    Ok(PositionStatusReport::new(
        account_id,
        instrument_id,
        position_side,
        quantity,
        ts_last,
        ts_init,
        None, // Will generate a new UUID4
        venue_position_id,
        avg_px_open,
    ))
}

/// Parses a Bybit wallet balance into a Nautilus account state.
///
/// # Errors
///
/// Returns an error if:
/// - Balance data cannot be parsed.
/// - Currency is invalid.
pub fn parse_account_state(
    wallet_balance: &BybitWalletBalance,
    account_id: AccountId,
    ts_init: UnixNanos,
) -> anyhow::Result<AccountState> {
    let mut balances = Vec::new();

    for coin in &wallet_balance.coin {
        let total_dec = coin.wallet_balance - coin.spot_borrow;
        let locked_dec = coin.locked;

        let currency = get_currency(&coin.coin);
        balances.push(AccountBalance::from_total_and_locked(
            total_dec, locked_dec, currency,
        )?);
    }

    let mut margins = Vec::new();
    let mut info = None;

    if is_portfolio_margin(
        wallet_balance
            .coin
            .iter()
            .map(|coin| coin.total_position_mm.as_deref()),
    ) {
        let (margin, portfolio_info) = parse_portfolio_margin(
            &wallet_balance.total_initial_margin,
            &wallet_balance.total_maintenance_margin,
            &wallet_balance.total_available_balance,
            &wallet_balance.account_im_rate,
            &wallet_balance.account_mm_rate,
        )?;
        margins.extend(margin);
        info = portfolio_info;
    } else {
        for coin in &wallet_balance.coin {
            // Position IM is reserved against open positions; order IM is reserved against
            // pending orders. Sum both so an account that only has open orders still
            // reports a non-zero initial margin.
            let position_im_dec = match &coin.total_position_im {
                Some(im) if !im.is_empty() => {
                    decimal::parse(im).context("invalid totalPositionIM")?
                }
                _ => Decimal::ZERO,
            };

            let order_im_dec = match &coin.total_order_im {
                Some(im) if !im.is_empty() => decimal::parse(im).context("invalid totalOrderIM")?,
                _ => Decimal::ZERO,
            };

            let initial_margin_dec = position_im_dec
                .checked_add(order_im_dec)
                .context("initial margin overflowed")?;

            let maintenance_margin_dec = match &coin.total_position_mm {
                Some(mm) if !mm.is_empty() => {
                    decimal::parse(mm).context("invalid totalPositionMM")?
                }
                _ => Decimal::ZERO,
            };

            anyhow::ensure!(
                position_im_dec >= Decimal::ZERO
                    && order_im_dec >= Decimal::ZERO
                    && maintenance_margin_dec >= Decimal::ZERO,
                "margin must be non-negative"
            );

            if initial_margin_dec.is_zero() && maintenance_margin_dec.is_zero() {
                continue;
            }

            let currency = get_currency(&coin.coin);
            let initial_margin = Money::from_decimal(initial_margin_dec, currency)?;
            let maintenance_margin = Money::from_decimal(maintenance_margin_dec, currency)?;

            margins.push(MarginBalance::new(initial_margin, maintenance_margin, None));
        }
    }

    let account_type = AccountType::Margin;
    let is_reported = true;
    let event_id = UUID4::new();

    // Use current time as ts_event since Bybit doesn't provide this in wallet balance
    let ts_event = ts_init;

    Ok(AccountState::new(
        account_id,
        account_type,
        balances,
        margins,
        is_reported,
        event_id,
        ts_event,
        ts_init,
        None,
    )
    .with_info(info))
}

/// Returns whether Bybit reports the wallet coins under portfolio margin.
///
/// In portfolio margin mode Bybit returns `""` for every coin's `totalPositionMM` and reports
/// margin only through the account-level USD totals.
pub(crate) fn is_portfolio_margin<'a>(
    coins_position_mm: impl IntoIterator<Item = Option<&'a str>>,
) -> bool {
    let mut coins_position_mm = coins_position_mm.into_iter().peekable();
    coins_position_mm.peek().is_some() && coins_position_mm.all(|mm| mm == Some(""))
}

/// Parses Bybit's account-level portfolio margin values, which are in USD.
///
/// Returns the account-wide margin, or `None` when both requirements are zero, and the remaining
/// account-level risk values for [`AccountState::info`].
pub(crate) fn parse_portfolio_margin(
    total_initial_margin: &str,
    total_maintenance_margin: &str,
    total_available_balance: &str,
    account_im_rate: &str,
    account_mm_rate: &str,
) -> anyhow::Result<(Option<MarginBalance>, Option<Params>)> {
    let parse_value = |raw: &str, field: &str| -> anyhow::Result<Decimal> {
        decimal::parse(raw).with_context(|| format!("invalid {field}"))
    };

    let initial_margin_dec = parse_value(total_initial_margin, "totalInitialMargin")?;
    let maintenance_margin_dec = parse_value(total_maintenance_margin, "totalMaintenanceMargin")?;

    anyhow::ensure!(
        initial_margin_dec >= Decimal::ZERO && maintenance_margin_dec >= Decimal::ZERO,
        "margin must be non-negative"
    );

    let margin = if initial_margin_dec.is_zero() && maintenance_margin_dec.is_zero() {
        None
    } else {
        Some(MarginBalance::new(
            Money::from_decimal_native(initial_margin_dec, Currency::USD())?,
            Money::from_decimal_native(maintenance_margin_dec, Currency::USD())?,
            None,
        ))
    };

    let mut info = IndexMap::new();

    for (key, raw, field) in [
        (
            "total_available_balance",
            total_available_balance,
            "totalAvailableBalance",
        ),
        ("account_im_rate", account_im_rate, "accountIMRate"),
        ("account_mm_rate", account_mm_rate, "accountMMRate"),
    ] {
        if !raw.is_empty() {
            let value = parse_value(raw, field)?;
            info.insert(key.to_string(), serde_json::Value::from(value.to_string()));
        }
    }

    let info = (!info.is_empty()).then(|| Params::new(info));

    Ok((margin, info))
}

pub(crate) fn parse_price_with_precision(
    value: &str,
    precision: u8,
    field: &str,
) -> anyhow::Result<Price> {
    let parsed = parse_decimal(value, field)?;
    Price::from_decimal_dp(parsed, precision).with_context(|| {
        format!("Failed to construct Price for {field} with precision {precision}")
    })
}

pub(crate) fn is_price_unset(value: &str) -> bool {
    value.is_empty() || parse_exact_decimal(value).is_ok_and(|price| price.is_zero())
}

pub(crate) fn parse_instrument_price(
    value: &str,
    instrument: &InstrumentAny,
    field: &str,
) -> anyhow::Result<Price> {
    let precision = instrument.price_precision();
    if !matches!(instrument, InstrumentAny::CryptoOption(_)) {
        return parse_price_with_precision(value, precision, field);
    }

    let decimal = parse_option_price_decimal(value, precision, field)?;
    let precision = precision.max(decimal.scale() as u8);
    Price::from_decimal_dp(decimal, precision)
        .with_context(|| format!("cannot represent option {field}='{value}' exactly"))
}

pub(crate) fn parse_exact_option_price(
    value: &str,
    precision: u8,
    field: &str,
) -> anyhow::Result<Price> {
    let decimal = parse_option_price_decimal(value, precision, field)?;
    anyhow::ensure!(
        decimal.scale() <= u32::from(precision),
        "option {field}='{value}' exceeds price precision {precision}"
    );
    Price::from_decimal_dp(decimal, precision)
        .with_context(|| format!("cannot represent option {field}='{value}' exactly"))
}

fn parse_option_price_decimal(value: &str, precision: u8, field: &str) -> anyhow::Result<Decimal> {
    let mut decimal = parse_exact_decimal(value)
        .with_context(|| format!("failed to parse option {field}='{value}'"))?;

    if decimal.scale() > u32::from(precision) {
        decimal = decimal.normalize();
    }

    anyhow::ensure!(
        u32::from(precision).max(decimal.scale()) <= u32::from(FIXED_PRECISION),
        "option {field}='{value}' exceeds supported price precision {FIXED_PRECISION}"
    );

    Ok(decimal)
}

pub(crate) fn parse_exact_decimal(value: &str) -> Result<Decimal, rust_decimal::Error> {
    Decimal::from_str_exact(value).or_else(|e| {
        let Some((_, fraction)) = value.split_once('.') else {
            return Err(e);
        };

        let trailing_zeros = fraction.len() - fraction.trim_end_matches('0').len();
        if trailing_zeros == 0 {
            return Err(e);
        }

        Decimal::from_str_exact(&value[..value.len() - trailing_zeros])
    })
}

pub(crate) fn parse_quantity_with_precision(
    value: &str,
    precision: u8,
    field: &str,
) -> anyhow::Result<Quantity> {
    let parsed = parse_decimal(value, field)?;
    Quantity::from_decimal_dp(parsed, precision).with_context(|| {
        format!("Failed to construct Quantity for {field} with precision {precision}")
    })
}

pub(crate) fn parse_price(value: &str, field: &str) -> anyhow::Result<Price> {
    Price::from_str(value).map_err(|e| anyhow::anyhow!("Failed to parse {field}='{value}': {e}"))
}

pub(crate) fn parse_quantity(value: &str, field: &str) -> anyhow::Result<Quantity> {
    Quantity::from_str(value).map_err(|e| anyhow::anyhow!("Failed to parse {field}='{value}': {e}"))
}

/// Parses an order size limit, returning `None` when it exceeds [`QUANTITY_MAX`].
pub(crate) fn parse_max_quantity(value: &str, field: &str) -> anyhow::Result<Option<Quantity>> {
    if parse_decimal(value, field)? > Decimal::try_from(QUANTITY_MAX)? {
        return Ok(None);
    }

    parse_quantity(value, field).map(Some)
}

pub(crate) fn parse_decimal(value: &str, field: &str) -> anyhow::Result<Decimal> {
    Decimal::from_str(value)
        .map_err(|e| anyhow::anyhow!("Failed to parse {field}='{value}' as Decimal: {e}"))
}

pub(crate) fn parse_millis_timestamp(value: &str, field: &str) -> anyhow::Result<UnixNanos> {
    let millis: u64 = value
        .parse()
        .with_context(|| format!("Failed to parse {field}='{value}' as u64 millis"))?;
    let nanos = millis
        .checked_mul(NANOSECONDS_IN_MILLISECOND)
        .context("millisecond timestamp overflowed when converting to nanoseconds")?;
    Ok(UnixNanos::from(nanos))
}

fn resolve_settlement_currency(
    settle_coin: &str,
    base_currency: Currency,
    quote_currency: Currency,
) -> anyhow::Result<Currency> {
    if settle_coin.eq_ignore_ascii_case(base_currency.code.as_str()) {
        Ok(base_currency)
    } else if settle_coin.eq_ignore_ascii_case(quote_currency.code.as_str()) {
        Ok(quote_currency)
    } else {
        Err(anyhow::anyhow!(
            "unrecognized settlement currency '{settle_coin}'"
        ))
    }
}

fn parse_instrument_currency(code: &str, field: &str) -> anyhow::Result<Currency> {
    check_valid_string_utf8(code, field)?;
    Ok(get_currency(code))
}

/// Returns a currency from the internal map or creates a new crypto currency.
///
/// Uses [`Currency::get_or_create_crypto`] to handle unknown currency codes,
/// which automatically registers newly listed Bybit assets.
pub fn get_currency(code: &str) -> Currency {
    Currency::get_or_create_crypto(code)
}

fn extract_strike_from_symbol(symbol: &str) -> anyhow::Result<Price> {
    let parts: Vec<&str> = symbol.split('-').collect();
    let strike = parts
        .get(2)
        .ok_or_else(|| anyhow::anyhow!("invalid option symbol '{symbol}'"))?;
    parse_price(strike, "option strike")
}

/// Resolves a Nautilus [`OrderType`] from Bybit order classification fields.
///
/// Bybit represents conditional orders using a combination of `orderType` (Market/Limit),
/// `stopOrderType` (Stop, `TakeProfit`, `StopLoss`, etc.), `triggerDirection` (RisesTo/FallsTo),
/// and `side` (Buy/Sell). This function maps all combinations to the appropriate Nautilus
/// conditional order types.
///
/// When `triggerDirection` is `None`, the stop order type is informational only (a parent
/// order with TP/SL metadata attached), so the order is classified as plain Market/Limit.
#[must_use]
pub fn parse_bybit_order_type(
    order_type: BybitOrderType,
    stop_order_type: BybitStopOrderType,
    trigger_direction: BybitTriggerDirection,
    side: BybitOrderSide,
) -> OrderType {
    if matches!(
        stop_order_type,
        BybitStopOrderType::None | BybitStopOrderType::Unknown
    ) {
        return match order_type {
            BybitOrderType::Market => OrderType::Market,
            BybitOrderType::Limit | BybitOrderType::Unknown => OrderType::Limit,
        };
    }

    // No trigger direction means TP/SL metadata on a parent order,
    // not a standalone conditional
    if trigger_direction == BybitTriggerDirection::None {
        return match order_type {
            BybitOrderType::Market => OrderType::Market,
            BybitOrderType::Limit | BybitOrderType::Unknown => OrderType::Limit,
        };
    }

    // TrailingStop maps to StopMarket/StopLimit because Bybit does not
    // provide the trailing offset fields needed for the dedicated types.
    match (order_type, trigger_direction, side) {
        (BybitOrderType::Market, BybitTriggerDirection::RisesTo, BybitOrderSide::Buy) => {
            OrderType::StopMarket
        }
        (BybitOrderType::Market, BybitTriggerDirection::FallsTo, BybitOrderSide::Buy) => {
            OrderType::MarketIfTouched
        }
        (BybitOrderType::Market, BybitTriggerDirection::FallsTo, BybitOrderSide::Sell) => {
            OrderType::StopMarket
        }
        (BybitOrderType::Market, BybitTriggerDirection::RisesTo, BybitOrderSide::Sell) => {
            OrderType::MarketIfTouched
        }
        (BybitOrderType::Limit, BybitTriggerDirection::RisesTo, BybitOrderSide::Buy) => {
            OrderType::StopLimit
        }
        (BybitOrderType::Limit, BybitTriggerDirection::FallsTo, BybitOrderSide::Buy) => {
            OrderType::LimitIfTouched
        }
        (BybitOrderType::Limit, BybitTriggerDirection::FallsTo, BybitOrderSide::Sell) => {
            OrderType::StopLimit
        }
        (BybitOrderType::Limit, BybitTriggerDirection::RisesTo, BybitOrderSide::Sell) => {
            OrderType::LimitIfTouched
        }
        _ => match order_type {
            BybitOrderType::Market => OrderType::Market,
            BybitOrderType::Limit | BybitOrderType::Unknown => OrderType::Limit,
        },
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "trigger classification depends on the venue order fields and verified local intent"
)]
pub(crate) fn parse_order_report_trigger(
    instrument: &InstrumentAny,
    spot_stop: bool,
    order_type: BybitOrderType,
    side: BybitOrderSide,
    direction: BybitTriggerDirection,
    trigger_price: &str,
    creation_price: &str,
    local_order_type: Option<OrderType>,
) -> anyhow::Result<(Option<Price>, BybitTriggerDirection)> {
    if !spot_stop
        || direction != BybitTriggerDirection::None
        || order_type == BybitOrderType::Unknown
        || side == BybitOrderSide::Unknown
    {
        let price = (!is_price_unset(trigger_price))
            .then(|| parse_instrument_price(trigger_price, instrument, "order.triggerPrice"))
            .transpose()?;
        return Ok((price, direction));
    }

    let trigger = parse_exact_decimal(trigger_price).context("Invalid Spot trigger price")?;
    if let Some(order_type) = local_order_type
        && let Some(side) = side.into()
        && let Some(direction) = trigger_direction(order_type, side, true)
    {
        let price = Price::from_decimal_dp(trigger, instrument.price_precision())?;
        anyhow::ensure!(
            trigger > Decimal::ZERO && price.as_decimal() == trigger,
            "Invalid Spot trigger price {trigger} for {}",
            instrument.id()
        );
        return Ok((Some(price), direction));
    }

    let direction = spot_trigger_direction(trigger, creation_price)?;
    let price = Price::from_decimal_dp(trigger, instrument.price_precision())?;
    Ok((Some(price), direction))
}

pub(crate) fn spot_trigger_direction(
    trigger: Decimal,
    creation_price: &str,
) -> anyhow::Result<BybitTriggerDirection> {
    let reference = parse_exact_decimal(creation_price).context("Invalid Spot creation price")?;
    anyhow::ensure!(
        trigger > Decimal::ZERO && reference > Decimal::ZERO && trigger != reference,
        "Cannot determine Spot trigger direction from trigger price {trigger} and creation price {reference}"
    );

    Ok(if trigger > reference {
        BybitTriggerDirection::RisesTo
    } else {
        BybitTriggerDirection::FallsTo
    })
}

pub(crate) fn spot_cancel_after_trigger(status: BybitOrderStatus, filled_qty: Quantity) -> bool {
    // Bybit reports a Spot stop canceled before its trigger as Deactivated.
    status == BybitOrderStatus::Canceled || filled_qty.is_positive()
}

pub(crate) fn parse_order_report_status(
    status: BybitOrderStatus,
    order_type: OrderType,
    spot_stop: bool,
    filled_qty: Quantity,
    reject_reason: &str,
) -> OrderStatus {
    match status {
        BybitOrderStatus::New
            if spot_stop
                && matches!(order_type, OrderType::StopLimit | OrderType::LimitIfTouched) =>
        {
            OrderStatus::Triggered
        }
        BybitOrderStatus::Triggered
            if spot_stop
                && matches!(
                    order_type,
                    OrderType::StopMarket | OrderType::MarketIfTouched
                ) =>
        {
            OrderStatus::Accepted
        }
        BybitOrderStatus::Created | BybitOrderStatus::New | BybitOrderStatus::Untriggered => {
            OrderStatus::Accepted
        }
        // The order state machine disallows rejection after a partial fill
        BybitOrderStatus::Rejected if filled_qty.is_positive() => OrderStatus::Canceled,
        BybitOrderStatus::Rejected => OrderStatus::Rejected,
        BybitOrderStatus::PartiallyFilled => OrderStatus::PartiallyFilled,
        BybitOrderStatus::Filled => OrderStatus::Filled,
        // Bybit reports a post-only order that would take liquidity as Cancelled
        BybitOrderStatus::Canceled
            if filled_qty.is_zero() && bybit_rejection_due_post_only(reject_reason) =>
        {
            OrderStatus::Rejected
        }
        BybitOrderStatus::Canceled
        | BybitOrderStatus::PartiallyFilledCanceled
        | BybitOrderStatus::Deactivated => OrderStatus::Canceled,
        BybitOrderStatus::Triggered => OrderStatus::Triggered,
    }
}

/// Parses a Bybit order into a Nautilus `OrderStatusReport`.
///
/// Copies a venue `rejectReason` into `cancel_reason`, except `EC_NoError`. When the mapped
/// status is `Rejected` and `rejectReason` is empty or `EC_NoError`, the reason is
/// `venue omitted rejectReason`.
pub fn parse_order_status_report(
    order: &crate::http::models::BybitOrder,
    instrument: &InstrumentAny,
    account_id: AccountId,
    ts_init: UnixNanos,
) -> anyhow::Result<OrderStatusReport> {
    parse_order_status_report_with_local_type(order, instrument, account_id, ts_init, None)
}

pub(crate) fn parse_order_status_report_with_local_type(
    order: &crate::http::models::BybitOrder,
    instrument: &InstrumentAny,
    account_id: AccountId,
    ts_init: UnixNanos,
    local_order_type: Option<OrderType>,
) -> anyhow::Result<OrderStatusReport> {
    let instrument_id = instrument.id();
    let venue_order_id = VenueOrderId::new(order.order_id);

    let order_side: Option<OrderSide> = order.side.into();

    let spot_stop = order.stop_order_type == BybitStopOrderType::Stop
        && BybitProductType::from_suffix(instrument_id.symbol.as_str())
            == Some(BybitProductType::Spot);
    let (trigger_price, direction) = parse_order_report_trigger(
        instrument,
        spot_stop,
        order.order_type,
        order.side,
        order.trigger_direction,
        &order.trigger_price,
        &order.last_price_on_created,
        local_order_type,
    )?;
    let order_type = parse_bybit_order_type(
        order.order_type,
        order.stop_order_type,
        direction,
        order.side,
    );

    let time_in_force: TimeInForce = match order.time_in_force {
        BybitTimeInForce::Gtc => TimeInForce::Gtc,
        BybitTimeInForce::Ioc => TimeInForce::Ioc,
        BybitTimeInForce::Fok => TimeInForce::Fok,
        BybitTimeInForce::PostOnly | BybitTimeInForce::Rpi => TimeInForce::Gtc,
    };

    let filled_qty = parse_quantity_with_precision(
        &order.cum_exec_qty,
        instrument.size_precision(),
        "order.cumExecQty",
    )?;
    let quantity = parse_order_report_quantity(
        &order.qty,
        instrument.size_precision(),
        order.market_unit,
        order.order_status,
        filled_qty,
    )?;

    let order_status = parse_order_report_status(
        order.order_status,
        order_type,
        spot_stop,
        filled_qty,
        order.reject_reason.as_str(),
    );

    let ts_accepted = parse_millis_timestamp(&order.created_time, "order.createdTime")?;
    let ts_last = parse_millis_timestamp(&order.updated_time, "order.updatedTime")?;

    let mut report = OrderStatusReport::new(
        account_id,
        instrument_id,
        None,
        venue_order_id,
        order_side,
        order_type,
        time_in_force,
        order_status,
        quantity,
        filled_qty,
        ts_accepted,
        ts_last,
        ts_init,
        Some(UUID4::new()),
    );

    if !order.order_link_id.is_empty() {
        report = report.with_client_order_id(ClientOrderId::new(order.order_link_id));
    }

    if !is_price_unset(&order.price) {
        let price = parse_instrument_price(&order.price, instrument, "order.price")?;
        report = report.with_price(price);
    }

    if let Some(avg_price) = &order.avg_price
        && !is_price_unset(avg_price)
    {
        let avg_px = avg_price
            .parse::<Decimal>()
            .with_context(|| format!("Failed to parse avg_price='{avg_price}' as Decimal"))?;
        report = report.with_avg_px(avg_px);
    }

    if let Some(trigger_price) = trigger_price {
        report = report.with_trigger_price(trigger_price);

        // Set trigger_type for conditional orders
        let trigger_type: TriggerType = order.trigger_by.into();
        report = report.with_trigger_type(trigger_type);
    }

    if let Some(venue_position_id) = make_hedge_venue_position_id(instrument_id, order.position_idx)
    {
        report = report.with_venue_position_id(venue_position_id);
    }

    if order.reduce_only {
        report = report.with_reduce_only(true);
    }

    if matches!(
        order.time_in_force,
        BybitTimeInForce::PostOnly | BybitTimeInForce::Rpi
    ) {
        report = report.with_post_only(true);
    }

    let reject_reason = order.reject_reason.as_str();
    let report = report_with_reject_reason(report, reject_reason, order_status);

    Ok(report)
}

pub(crate) fn parse_order_report_quantity(
    order_qty: &str,
    size_precision: u8,
    market_unit: Option<BybitMarketUnit>,
    order_status: BybitOrderStatus,
    filled_qty: Quantity,
) -> anyhow::Result<Quantity> {
    if order_status == BybitOrderStatus::Filled
        && market_unit == Some(BybitMarketUnit::QuoteCoin)
        && filled_qty.is_positive()
    {
        return Ok(filled_qty);
    }

    parse_quantity_with_precision(order_qty, size_precision, "order.qty")
}

fn report_with_reject_reason(
    report: OrderStatusReport,
    reject_reason: &str,
    order_status: OrderStatus,
) -> OrderStatusReport {
    if !reject_reason.is_empty() && reject_reason != "EC_NoError" {
        report.with_cancel_reason(reject_reason.to_string())
    } else if order_status == OrderStatus::Rejected {
        // Reconciliation substitutes UNKNOWN when cancel_reason is absent
        report.with_cancel_reason("venue omitted rejectReason".to_string())
    } else {
        report
    }
}

/// Returns the `marketUnit` parameter for spot market orders.
#[must_use]
pub fn spot_market_unit(
    product_type: BybitProductType,
    order_type: BybitOrderType,
    is_quote_quantity: bool,
) -> Option<BybitMarketUnit> {
    if product_type == BybitProductType::Spot && order_type == BybitOrderType::Market {
        if is_quote_quantity {
            Some(BybitMarketUnit::QuoteCoin)
        } else {
            Some(BybitMarketUnit::BaseCoin)
        }
    } else {
        None
    }
}

/// Returns the `isLeverage` parameter (spot-only).
#[must_use]
pub fn spot_leverage(product_type: BybitProductType, is_leverage: bool) -> Option<i32> {
    if product_type == BybitProductType::Spot {
        Some(i32::from(is_leverage))
    } else {
        None
    }
}

pub(crate) fn map_order_type(order_type: OrderType) -> anyhow::Result<(BybitOrderType, bool)> {
    match order_type {
        OrderType::Market => Ok((BybitOrderType::Market, false)),
        OrderType::Limit => Ok((BybitOrderType::Limit, false)),
        OrderType::StopMarket | OrderType::MarketIfTouched => Ok((BybitOrderType::Market, true)),
        OrderType::StopLimit | OrderType::LimitIfTouched => Ok((BybitOrderType::Limit, true)),
        _ => anyhow::bail!("unsupported order type for Bybit: {order_type}"),
    }
}

pub(crate) fn order_trigger_params(
    product_type: BybitProductType,
    order_type: OrderType,
    order_side: OrderSide,
    is_stop_order: bool,
) -> (Option<BybitOrderFilter>, Option<BybitTriggerDirection>) {
    if product_type.is_spot() && is_stop_order {
        (Some(BybitOrderFilter::StopOrder), None)
    } else {
        (
            None,
            trigger_direction(order_type, order_side, is_stop_order),
        )
    }
}

/// Returns the trigger direction for stop and MIT orders.
#[must_use]
pub fn trigger_direction(
    order_type: OrderType,
    order_side: OrderSide,
    is_stop_order: bool,
) -> Option<BybitTriggerDirection> {
    if !is_stop_order {
        return None;
    }

    match (order_type, order_side) {
        (OrderType::StopMarket | OrderType::StopLimit, OrderSide::Buy) => {
            Some(BybitTriggerDirection::RisesTo)
        }
        (OrderType::StopMarket | OrderType::StopLimit, OrderSide::Sell) => {
            Some(BybitTriggerDirection::FallsTo)
        }
        (OrderType::MarketIfTouched | OrderType::LimitIfTouched, OrderSide::Buy) => {
            Some(BybitTriggerDirection::FallsTo)
        }
        (OrderType::MarketIfTouched | OrderType::LimitIfTouched, OrderSide::Sell) => {
            Some(BybitTriggerDirection::RisesTo)
        }
        _ => None,
    }
}

/// Maps Nautilus time-in-force to Bybit's TIF.
///
/// GTD maps to GTC. Market orders omit TIF; post-only limit orders use `PostOnly`.
///
/// # Errors
///
/// Returns an error if the time in force is unsupported, including for market and post-only orders.
/// The error contains the unsupported value.
pub fn map_time_in_force(
    order_type: BybitOrderType,
    time_in_force: Option<TimeInForce>,
    post_only: Option<bool>,
) -> Result<Option<BybitTimeInForce>, TimeInForce> {
    let mapped = match time_in_force {
        Some(TimeInForce::Gtc | TimeInForce::Gtd) => Some(BybitTimeInForce::Gtc),
        Some(TimeInForce::Ioc) => Some(BybitTimeInForce::Ioc),
        Some(TimeInForce::Fok) => Some(BybitTimeInForce::Fok),
        Some(tif) => return Err(tif),
        None => None,
    };

    if order_type == BybitOrderType::Market {
        return Ok(None);
    }

    if post_only == Some(true) {
        return Ok(Some(BybitTimeInForce::PostOnly));
    }

    Ok(mapped)
}

/// Converts an optional `UnixNanos` timestamp to optional milliseconds.
pub fn nanos_to_millis(value: Option<UnixNanos>) -> Option<i64> {
    value.map(|nanos| nanos_to_millis_u64(nanos.as_u64()) as i64)
}

/// Parsed and validated Bybit TP/SL parameters from a `SubmitOrder.params` map.
#[derive(Debug, Default)]
pub struct BybitTpSlParams {
    pub take_profit: Option<Price>,
    pub stop_loss: Option<Price>,
    pub tp_trigger_by: Option<BybitTriggerType>,
    pub sl_trigger_by: Option<BybitTriggerType>,
    pub tp_order_type: Option<BybitOrderType>,
    pub sl_order_type: Option<BybitOrderType>,
    pub tp_limit_price: Option<String>,
    pub sl_limit_price: Option<String>,
    pub tp_trigger_price: Option<String>,
    pub sl_trigger_price: Option<String>,
    pub tpsl_mode: Option<BybitTpSlMode>,
    pub close_on_trigger: Option<bool>,
    pub is_leverage: bool,
    pub order_iv: Option<String>,
    pub mmp: Option<bool>,
    pub smp_type: Option<BybitOrderSmpType>,
    pub position_idx: Option<BybitPositionIdx>,
    pub bbo_side_type: Option<BybitBboSideType>,
    pub bbo_level: Option<String>,
}

impl BybitTpSlParams {
    pub fn has_tp_sl(&self) -> bool {
        self.take_profit.is_some() || self.stop_loss.is_some()
    }

    pub fn has_bbo(&self) -> bool {
        self.bbo_side_type.is_some()
    }

    /// Projects the native TP/SL and option fields onto the bundle the HTTP `submit_order` entry
    /// expects. BBO, `position_idx`, `smp_type`, and leverage stay separate because they are
    /// already first-class arguments on the `submit_order` signature.
    #[must_use]
    pub fn to_native_tp_sl(&self) -> BybitNativeTpSlParams {
        BybitNativeTpSlParams {
            take_profit: self.take_profit.map(|p| p.to_string()),
            stop_loss: self.stop_loss.map(|p| p.to_string()),
            tp_trigger_by: self.tp_trigger_by,
            sl_trigger_by: self.sl_trigger_by,
            tp_order_type: self.tp_order_type,
            sl_order_type: self.sl_order_type,
            tp_limit_price: self.tp_limit_price.clone(),
            sl_limit_price: self.sl_limit_price.clone(),
            tpsl_mode: self.tpsl_mode,
            close_on_trigger: self.close_on_trigger,
            order_iv: self.order_iv.clone(),
            mmp: self.mmp,
        }
    }
}

/// Extracts a string value from params, accepting both string and numeric JSON values.
pub fn get_price_str(params: &Params, key: &str) -> Option<String> {
    let value = params.get(key)?;
    if let Some(s) = value.as_str() {
        Some(s.to_string())
    } else {
        let raw = value.as_number()?.to_string();

        if raw.contains('e')
            && let Ok(number) = decimal::parse(&raw)
        {
            return Some(number.to_string());
        }

        Some(raw)
    }
}

/// Parses a Bybit margin action from a `query_account` parameter, accepting the
/// `BybitMarginAction` enum's snake_case and Python variant spellings.
#[must_use]
pub fn parse_margin_action(s: &str) -> Option<BybitMarginAction> {
    match s.to_ascii_lowercase().as_str() {
        "borrow" => Some(BybitMarginAction::Borrow),
        "repay" => Some(BybitMarginAction::Repay),
        "get_borrow_amount" => Some(BybitMarginAction::GetBorrowAmount),
        _ => None,
    }
}

/// Parses a Bybit self-match prevention type from an order parameter or configuration value.
///
/// # Errors
///
/// Returns an error if the value falls outside the four types Bybit accepts on an order.
pub fn parse_smp_type(s: &str) -> anyhow::Result<BybitOrderSmpType> {
    match s.to_ascii_lowercase().as_str() {
        "none" => Ok(BybitOrderSmpType::None),
        "cancelmaker" => Ok(BybitOrderSmpType::CancelMaker),
        "canceltaker" => Ok(BybitOrderSmpType::CancelTaker),
        "cancelboth" => Ok(BybitOrderSmpType::CancelBoth),
        _ => anyhow::bail!(
            "invalid Bybit smp_type: '{s}', expected None, CancelMaker, CancelTaker, or CancelBoth"
        ),
    }
}

/// Deserializes an optional self-match prevention type for a client configuration.
///
/// Routes the configured text through [`parse_smp_type`] so a serialized config reports an unknown
/// value instead of carrying it silently.
///
/// # Errors
///
/// Returns an error if the value falls outside the four types Bybit accepts on an order.
pub fn deserialize_optional_smp_type<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<BybitOrderSmpType>, D::Error> {
    let Some(value) = Option::<String>::deserialize(d)? else {
        return Ok(None);
    };

    parse_smp_type(&value).map(Some).map_err(D::Error::custom)
}

pub fn parse_bbo_side_type(s: &str) -> anyhow::Result<BybitBboSideType> {
    match s.to_ascii_lowercase().as_str() {
        "queue" => Ok(BybitBboSideType::Queue),
        "counterparty" => Ok(BybitBboSideType::Counterparty),
        _ => anyhow::bail!("invalid Bybit bbo_side_type: '{s}', expected Queue or Counterparty"),
    }
}

pub fn parse_bbo_level(s: String) -> anyhow::Result<String> {
    match s.as_str() {
        "1" | "2" | "3" | "4" | "5" => Ok(s),
        _ => anyhow::bail!("invalid 'bbo_level': '{s}', expected 1, 2, 3, 4, or 5"),
    }
}

/// Parses Bybit TP/SL parameters from an optional params map.
pub fn parse_bybit_tp_sl_params(params: Option<&Params>) -> anyhow::Result<BybitTpSlParams> {
    let Some(params) = params else {
        return Ok(BybitTpSlParams::default());
    };

    let mut result = BybitTpSlParams {
        is_leverage: params.get_bool("is_leverage").unwrap_or(false),
        ..Default::default()
    };

    if let Some(s) = get_price_str(params, "take_profit") {
        let p =
            Price::from_str(&s).map_err(|e| anyhow::anyhow!("invalid 'take_profit' price: {e}"))?;

        if p.as_decimal() < Decimal::ZERO {
            anyhow::bail!("invalid 'take_profit' price: '{s}', expected a non-negative value");
        }
        result.take_profit = Some(p);
    }

    if let Some(s) = get_price_str(params, "stop_loss") {
        let p =
            Price::from_str(&s).map_err(|e| anyhow::anyhow!("invalid 'stop_loss' price: {e}"))?;

        if p.as_decimal() < Decimal::ZERO {
            anyhow::bail!("invalid 'stop_loss' price: '{s}', expected a non-negative value");
        }
        result.stop_loss = Some(p);
    }

    for (key, setter) in [
        (
            "tp_limit_price",
            &mut result.tp_limit_price as &mut Option<String>,
        ),
        ("sl_limit_price", &mut result.sl_limit_price),
        ("tp_trigger_price", &mut result.tp_trigger_price),
        ("sl_trigger_price", &mut result.sl_trigger_price),
    ] {
        if let Some(s) = get_price_str(params, key) {
            let v =
                decimal::parse(&s).with_context(|| format!("invalid price for '{key}': '{s}'"))?;

            if s.contains('_') || v < Decimal::ZERO {
                anyhow::bail!(
                    "invalid price for '{key}': '{s}', expected a finite non-negative number"
                );
            }
            *setter = Some(s);
        }
    }

    if let Some(s) = params.get_str("tp_trigger_by") {
        result.tp_trigger_by = Some(parse_trigger_type(s)?);
    }

    if let Some(s) = params.get_str("sl_trigger_by") {
        result.sl_trigger_by = Some(parse_trigger_type(s)?);
    }

    if let Some(s) = params.get_str("tp_order_type") {
        result.tp_order_type = Some(parse_tp_sl_order_type(s)?);
    }

    if let Some(s) = params.get_str("sl_order_type") {
        result.sl_order_type = Some(parse_tp_sl_order_type(s)?);
    }

    if let Some(s) = params.get_str("tpsl_mode") {
        result.tpsl_mode = Some(parse_tpsl_mode(s)?);
    }

    let has_tp_fields = result.tp_trigger_by.is_some()
        || result.tp_order_type.is_some()
        || result.tp_limit_price.is_some()
        || result.tp_trigger_price.is_some();

    let has_sl_fields = result.sl_trigger_by.is_some()
        || result.sl_order_type.is_some()
        || result.sl_limit_price.is_some()
        || result.sl_trigger_price.is_some();

    if result.take_profit.is_none() && has_tp_fields {
        anyhow::bail!("TP override fields require 'take_profit' to be set");
    }

    if result.stop_loss.is_none() && has_sl_fields {
        anyhow::bail!("SL override fields require 'stop_loss' to be set");
    }

    if result.tp_order_type == Some(BybitOrderType::Limit) && result.tp_limit_price.is_none() {
        anyhow::bail!("'tp_order_type' is 'Limit' but 'tp_limit_price' was not provided");
    }

    if result.sl_order_type == Some(BybitOrderType::Limit) && result.sl_limit_price.is_none() {
        anyhow::bail!("'sl_order_type' is 'Limit' but 'sl_limit_price' was not provided");
    }

    if result.tp_limit_price.is_some() && result.tp_order_type != Some(BybitOrderType::Limit) {
        anyhow::bail!("'tp_limit_price' requires 'tp_order_type' to be 'Limit'");
    }

    if result.sl_limit_price.is_some() && result.sl_order_type != Some(BybitOrderType::Limit) {
        anyhow::bail!("'sl_limit_price' requires 'sl_order_type' to be 'Limit'");
    }

    result.close_on_trigger = params.get_bool("close_on_trigger");

    if let Some(value) = params.get("order_iv") {
        match get_price_str(params, "order_iv") {
            Some(s) => result.order_iv = Some(s),
            None => {
                anyhow::bail!("invalid type for 'order_iv': {value}, expected string or number")
            }
        }
    }

    if let Some(value) = params.get("mmp") {
        match value.as_bool() {
            Some(b) => result.mmp = Some(b),
            None => anyhow::bail!("invalid type for 'mmp': {value}, expected bool"),
        }
    }

    if let Some(value) = params.get("smp_type") {
        let smp_type = value.as_str().ok_or_else(|| {
            anyhow::anyhow!("invalid type for 'smp_type': {value}, expected string")
        })?;
        result.smp_type = Some(parse_smp_type(smp_type)?);
    }

    if let Some(value) = params.get("position_idx") {
        let idx = value.as_i64().ok_or_else(|| {
            anyhow::anyhow!("invalid type for 'position_idx': {value}, expected integer")
        })?;
        result.position_idx = Some(match idx {
            0 => BybitPositionIdx::OneWay,
            1 => BybitPositionIdx::BuyHedge,
            2 => BybitPositionIdx::SellHedge,
            _ => anyhow::bail!("invalid 'position_idx': {idx}, expected 0, 1, or 2"),
        });
    }

    let has_bbo_side_type = params.get("bbo_side_type").is_some();
    let has_bbo_level = params.get("bbo_level").is_some();

    if has_bbo_side_type != has_bbo_level {
        anyhow::bail!("'bbo_side_type' and 'bbo_level' must be provided together");
    }

    if let Some(value) = params.get("bbo_side_type") {
        let side_type = value.as_str().ok_or_else(|| {
            anyhow::anyhow!("invalid type for 'bbo_side_type': {value}, expected string")
        })?;
        result.bbo_side_type = Some(parse_bbo_side_type(side_type)?);
    }

    if let Some(value) = params.get("bbo_level") {
        let level = if let Some(s) = value.as_str() {
            s.to_string()
        } else if let Some(i) = value.as_i64() {
            i.to_string()
        } else if let Some(u) = value.as_u64() {
            u.to_string()
        } else {
            anyhow::bail!("invalid type for 'bbo_level': {value}, expected string or integer");
        };
        result.bbo_level = Some(parse_bbo_level(level)?);
    }

    Ok(result)
}

pub(crate) fn parse_trigger_type(s: &str) -> anyhow::Result<BybitTriggerType> {
    match s {
        "LastPrice" => Ok(BybitTriggerType::LastPrice),
        "MarkPrice" => Ok(BybitTriggerType::MarkPrice),
        "IndexPrice" => Ok(BybitTriggerType::IndexPrice),
        _ => anyhow::bail!(
            "invalid Bybit trigger type: '{s}', expected LastPrice, MarkPrice, or IndexPrice"
        ),
    }
}

pub(crate) fn parse_tp_sl_order_type(s: &str) -> anyhow::Result<BybitOrderType> {
    match s {
        "Market" => Ok(BybitOrderType::Market),
        "Limit" => Ok(BybitOrderType::Limit),
        _ => anyhow::bail!("invalid Bybit TP/SL order type: '{s}', expected Market or Limit"),
    }
}

// A plain `serde_json` deserialize would accept unknown strings: `BybitTpSlMode` carries a
// `#[serde(other)] Unknown` variant, so garbage would silently map to `Unknown`.
pub(crate) fn parse_tpsl_mode(s: &str) -> anyhow::Result<BybitTpSlMode> {
    match s {
        "Full" => Ok(BybitTpSlMode::Full),
        "Partial" => Ok(BybitTpSlMode::Partial),
        _ => anyhow::bail!("invalid Bybit TP/SL mode: '{s}', expected Full or Partial"),
    }
}

#[cfg(test)]
mod tests {
    use nautilus_execution::reconciliation::{
        generate_external_order_status_events, initialize_external_order_price,
    };
    use nautilus_model::{
        data::BarSpecification,
        enums::{AggregationSource, BarAggregation, PositionSide, PriceType},
        events::{OrderEventAny, order::spec::OrderInitializedSpec},
        orders::{Order, OrderAny, RECONCILIATION_PRICE_UNKNOWN_TAG},
    };
    use rstest::rstest;
    use rust_decimal_macros::dec;
    use serde_json::json;

    use super::*;
    use crate::{
        common::{
            enums::{
                BybitExecType, BybitOrderSide, BybitOrderType, BybitStopOrderType,
                BybitTriggerDirection,
            },
            testing::{eth_option_definition, eth_option_instrument, load_test_json},
        },
        http::models::{
            BybitInstrumentInverseResponse, BybitInstrumentLinearResponse,
            BybitInstrumentOptionResponse, BybitInstrumentSpotResponse, BybitKlinesResponse,
            BybitOpenOrdersResponse, BybitOrder, BybitOrderbookResponse, BybitPositionListResponse,
            BybitTradeHistoryResponse, BybitTradesResponse, BybitWalletBalanceResponse,
        },
        websocket::{messages::BybitWsTradeMsg, parse::parse_ws_trade_tick},
    };

    const TS: UnixNanos = UnixNanos::new(1_700_000_000_000_000_000);

    #[rstest]
    #[case("100000000.00000001", Currency::BTC(), dec!(100000000.00000001))]
    #[case("0.006", Currency::USD(), dec!(0.01))]
    #[case("0.000000006", Currency::USDT(), dec!(0.00000001))]
    fn test_parse_optional_notional_preserves_decimal(
        #[case] raw: &str,
        #[case] currency: Currency,
        #[case] expected: Decimal,
    ) {
        let notional = parse_optional_notional(Some(raw), currency, "minNotionalValue")
            .unwrap()
            .unwrap();

        assert_eq!(notional, Money::from_decimal(expected, currency).unwrap());
    }

    #[rstest]
    #[case(None)]
    #[case(Some(""))]
    #[case(Some("  "))]
    fn test_parse_optional_notional_absent(#[case] raw: Option<&str>) {
        let result = parse_optional_notional(raw, Currency::USDT(), "minNotionalValue").unwrap();

        assert_eq!(result, None);
    }

    #[rstest]
    #[case("NaN")]
    #[case("inf")]
    #[case("-inf")]
    #[case("invalid")]
    #[case("1.00000000000000000000000000001")]
    #[case("0")]
    #[case("-1")]
    #[case("79228162514264337593543950335")]
    fn test_parse_optional_notional_rejects_invalid(#[case] raw: &str) {
        let result = parse_optional_notional(Some(raw), Currency::USDT(), "minNotionalValue");

        assert!(result.is_err());
    }

    #[rstest]
    #[case("0.004", Currency::USD())]
    #[case("0.005", Currency::USD())]
    #[case("0.000000004", Currency::USDT())]
    #[case("0.000000005", Currency::USDT())]
    fn test_parse_optional_notional_rejects_rounded_zero(
        #[case] raw: &str,
        #[case] currency: Currency,
    ) {
        let result = parse_optional_notional(Some(raw), currency, "minNotionalValue");

        assert_eq!(
            result.unwrap_err().to_string(),
            format!("minNotionalValue must be positive, was {raw}")
        );
    }

    #[rstest]
    fn test_parse_account_state_preserves_decimal_margins() {
        let json = load_test_json("http_get_wallet_balance.json");
        let mut response: BybitWalletBalanceResponse = serde_json::from_str(&json).unwrap();
        let wallet = &mut response.result.list[0];
        let coin = &mut wallet.coin[0];
        coin.total_position_im = Some("100000000.00000001".to_string());
        coin.total_order_im = Some("0.00000002".to_string());
        coin.total_position_mm = Some("100000000.00000001".to_string());
        let account_id = AccountId::from("BYBIT-001");

        let account = parse_account_state(wallet, account_id, TS).unwrap();

        let expected = MarginBalance::new(
            Money::from_decimal(dec!(100000000.00000003), Currency::BTC()).unwrap(),
            Money::from_decimal(dec!(100000000.00000001), Currency::BTC()).unwrap(),
            None,
        );

        assert_eq!(account.margins, vec![expected]);
    }

    #[rstest]
    #[case(None)]
    #[case(Some(""))]
    #[case(Some("0"))]
    fn test_parse_account_state_absent_margins(#[case] raw: Option<&str>) {
        let json = load_test_json("http_get_wallet_balance.json");
        let mut response: BybitWalletBalanceResponse = serde_json::from_str(&json).unwrap();
        let wallet = &mut response.result.list[0];
        let coin = &mut wallet.coin[0];
        coin.total_position_im = raw.map(str::to_string);
        coin.total_order_im = raw.map(str::to_string);
        coin.total_position_mm = raw.map(str::to_string);

        let account = parse_account_state(wallet, AccountId::from("BYBIT-001"), TS).unwrap();

        assert_eq!(account.margins, Vec::<MarginBalance>::new());
    }

    #[rstest]
    fn test_parse_account_state_rejects_margin_sum_overflow() {
        let json = load_test_json("http_get_wallet_balance.json");
        let mut response: BybitWalletBalanceResponse = serde_json::from_str(&json).unwrap();
        let wallet = &mut response.result.list[0];
        let coin = &mut wallet.coin[0];
        coin.total_position_im = Some(Decimal::MAX.to_string());
        coin.total_order_im = Some(Decimal::MAX.to_string());

        let result = parse_account_state(wallet, AccountId::from("BYBIT-001"), TS);

        assert_eq!(result.unwrap_err().to_string(), "initial margin overflowed");
    }

    #[rstest]
    fn test_parse_account_state_rejects_invalid_margin(
        #[values("totalPositionIM", "totalOrderIM", "totalPositionMM")] field: &str,
        #[values(
            "NaN",
            "inf",
            "invalid",
            "-1",
            "79228162514264337593543950335",
            "-0.00000000000000000000000000001",
            "2.00000000000000000000000000001"
        )]
        raw: &str,
    ) {
        let json = load_test_json("http_get_wallet_balance.json");
        let mut response: BybitWalletBalanceResponse = serde_json::from_str(&json).unwrap();
        let wallet = &mut response.result.list[0];
        let coin = &mut wallet.coin[0];
        coin.total_position_im = Some("2".to_string());
        coin.total_order_im = Some("3".to_string());
        coin.total_position_mm = Some("4".to_string());
        match field {
            "totalPositionIM" => coin.total_position_im = Some(raw.to_string()),
            "totalOrderIM" => coin.total_order_im = Some(raw.to_string()),
            "totalPositionMM" => coin.total_position_mm = Some(raw.to_string()),
            _ => unreachable!(),
        }

        let result = parse_account_state(wallet, AccountId::from("BYBIT-001"), TS);

        assert!(result.is_err());
    }

    #[rstest]
    fn test_parse_account_state_portfolio_margin() {
        let json = load_test_json("http_get_wallet_balance_portfolio_margin.json");
        let mut response: BybitWalletBalanceResponse = serde_json::from_str(&json).unwrap();
        let wallet = &mut response.result.list[0];
        wallet.account_im_rate = "0.0123".to_string();
        wallet.account_mm_rate = "0.0045".to_string();
        // Per-coin initial margin must not add entries beside the account totals
        wallet.coin[0].total_position_im = Some("1.5".to_string());
        wallet.coin[0].total_order_im = Some("0.25".to_string());
        let account_id = AccountId::from("BYBIT-001");

        let account = parse_account_state(wallet, account_id, TS).unwrap();

        let balance = |total: &str, locked: &str, free: &str| {
            AccountBalance::new(Money::from(total), Money::from(locked), Money::from(free))
        };

        let expected_margin = MarginBalance::new(
            Money::from_decimal_exact(dec!(4.37941891), Currency::USD()).unwrap(),
            Money::from_decimal_exact(dec!(3.64951576), Currency::USD()).unwrap(),
            None,
        );

        let expected_info = Params::new(IndexMap::from([
            (
                "total_available_balance".to_string(),
                json!("99830.32245542"),
            ),
            ("account_im_rate".to_string(), json!("0.0123")),
            ("account_mm_rate".to_string(), json!("0.0045")),
        ]));

        assert_eq!(account.account_id, account_id);
        assert_eq!(account.account_type, AccountType::Margin);
        assert_eq!(
            account.balances,
            vec![
                balance("50000 USDC", "0 USDC", "50000 USDC"),
                balance("1 BTC", "0 BTC", "1 BTC"),
                balance("1 ETH", "0 ETH", "1 ETH"),
                balance("49908.37595981 USDT", "5.5 USDT", "49902.87595981 USDT"),
            ]
        );
        assert_eq!(account.margins, vec![expected_margin]);
        assert_eq!(account.info, Some(expected_info));
        assert!(account.is_reported);
        assert_eq!(account.base_currency, None);
        assert_eq!(account.ts_event, TS);
        assert_eq!(account.ts_init, TS);
    }

    #[rstest]
    fn test_parse_account_state_regular_margin_ignores_account_totals() {
        let json = load_test_json("http_get_wallet_balance.json");
        let mut response: BybitWalletBalanceResponse = serde_json::from_str(&json).unwrap();
        let wallet = &mut response.result.list[0];
        wallet.total_initial_margin = "12.5".to_string();
        wallet.total_maintenance_margin = "3.25".to_string();
        wallet.total_available_balance = "990.5".to_string();
        wallet.account_im_rate = "0.0125".to_string();
        wallet.account_mm_rate = "0.0033".to_string();

        let account = parse_account_state(wallet, AccountId::from("BYBIT-001"), TS).unwrap();

        assert_eq!(account.margins, Vec::<MarginBalance>::new());
        assert_eq!(account.info, None);
    }

    #[rstest]
    #[case::empty(vec![], false)]
    #[case::single(vec![Some("")], true)]
    #[case::all(vec![Some(""), Some("")], true)]
    #[case::zero(vec![Some("0")], false)]
    #[case::absent(vec![None], false)]
    #[case::mixed_zero(vec![Some(""), Some("0")], false)]
    #[case::mixed_absent(vec![Some(""), None], false)]
    fn test_is_portfolio_margin(
        #[case] coins_position_mm: Vec<Option<&str>>,
        #[case] expected: bool,
    ) {
        assert_eq!(is_portfolio_margin(coins_position_mm), expected);
    }

    #[rstest]
    fn test_parse_portfolio_margin_maps_each_field() {
        let (margin, info) =
            parse_portfolio_margin("12.34567891", "5.4321", "990.5", "0.0125", "0.0033").unwrap();

        let expected_margin = MarginBalance::new(
            Money::from_decimal_exact(dec!(12.34567891), Currency::USD()).unwrap(),
            Money::from_decimal_exact(dec!(5.4321), Currency::USD()).unwrap(),
            None,
        );

        let expected_info = Params::new(IndexMap::from([
            ("total_available_balance".to_string(), json!("990.5")),
            ("account_im_rate".to_string(), json!("0.0125")),
            ("account_mm_rate".to_string(), json!("0.0033")),
        ]));

        assert_eq!(margin, Some(expected_margin));
        assert_eq!(info, Some(expected_info));
    }

    #[rstest]
    fn test_parse_portfolio_margin_rounds_beyond_native_scale() {
        let (margin, _) =
            parse_portfolio_margin("1.0000000009999999999", "0.5", "", "", "").unwrap();

        let expected_margin = MarginBalance::new(
            Money::from_decimal_exact(dec!(1.000000001), Currency::USD()).unwrap(),
            Money::from_decimal_exact(dec!(0.5), Currency::USD()).unwrap(),
            None,
        );

        assert_eq!(margin, Some(expected_margin));
    }

    #[rstest]
    #[case::zero("0", "0", "0")]
    #[case::empty_rate("0", "0", "")]
    fn test_parse_portfolio_margin_without_requirement(
        #[case] margin: &str,
        #[case] maintenance: &str,
        #[case] rate: &str,
    ) {
        let (margin, info) = parse_portfolio_margin(margin, maintenance, "", rate, "").unwrap();

        let expected_info = (!rate.is_empty()).then(|| {
            Params::new(IndexMap::from([(
                "account_im_rate".to_string(),
                json!(rate),
            )]))
        });

        assert_eq!(margin, None);
        assert_eq!(info, expected_info);
    }

    #[rstest]
    #[case::negative_initial("-1", "0", "0", "margin must be non-negative")]
    #[case::negative_maintenance("0", "-1", "0", "margin must be non-negative")]
    #[case::invalid_initial("NaN", "0", "0", "invalid totalInitialMargin")]
    #[case::invalid_maintenance("0", "inf", "0", "invalid totalMaintenanceMargin")]
    #[case::empty_initial("", "0", "0", "invalid totalInitialMargin")]
    #[case::empty_maintenance("0", "", "0", "invalid totalMaintenanceMargin")]
    #[case::invalid_rate("0", "0", "invalid", "invalid accountIMRate")]
    fn test_parse_portfolio_margin_rejects_invalid(
        #[case] initial: &str,
        #[case] maintenance: &str,
        #[case] rate: &str,
        #[case] expected: &str,
    ) {
        let result = parse_portfolio_margin(initial, maintenance, "0", rate, "0");

        assert_eq!(result.unwrap_err().to_string(), expected);
    }

    #[rstest]
    #[case(json!(u64::MAX), "18446744073709551615")]
    #[case(json!(i64::MIN), "-9223372036854775808")]
    #[case(json!(1.25), "1.25")]
    #[case(json!(55000.0), "55000.0")]
    #[case(json!(0.0000012), "0.0000012")]
    #[case(json!(1e16), "10000000000000000")]
    #[case(json!("123.4500"), "123.4500")]
    fn test_get_price_str_preserves_value(
        #[case] value: serde_json::Value,
        #[case] expected: &str,
    ) {
        let params = params_from(&[("take_profit", value)]);

        assert_eq!(
            get_price_str(&params, "take_profit").as_deref(),
            Some(expected)
        );
    }

    #[rstest]
    #[case(json!(null))]
    #[case(json!(true))]
    #[case(json!([]))]
    #[case(json!({}))]
    fn test_get_price_str_rejects_non_numeric(#[case] value: serde_json::Value) {
        let params = params_from(&[("take_profit", value)]);

        assert_eq!(get_price_str(&params, "take_profit"), None);
    }

    #[rstest]
    #[case::snake("borrow", BybitMarginAction::Borrow)]
    #[case::python_variant("BORROW", BybitMarginAction::Borrow)]
    #[case::repay_snake("repay", BybitMarginAction::Repay)]
    #[case::repay_variant("REPAY", BybitMarginAction::Repay)]
    #[case::query_snake("get_borrow_amount", BybitMarginAction::GetBorrowAmount)]
    #[case::query_variant("GET_BORROW_AMOUNT", BybitMarginAction::GetBorrowAmount)]
    fn test_parse_margin_action_accepts_param_spellings(
        #[case] action: &str,
        #[case] expected: BybitMarginAction,
    ) {
        assert_eq!(parse_margin_action(action), Some(expected));
    }

    #[rstest]
    #[case("lend")]
    #[case("")]
    #[case("borrow_all")]
    fn test_parse_margin_action_rejects_unknown_actions(#[case] action: &str) {
        assert_eq!(parse_margin_action(action), None);
    }

    fn linear_instrument() -> InstrumentAny {
        let json = load_test_json("http_get_instruments_linear.json");
        let response: BybitInstrumentLinearResponse = serde_json::from_str(&json).unwrap();
        let instrument = &response.result.list[0];
        parse_linear_instrument(instrument, TS, TS).unwrap()
    }

    #[rstest]
    fn test_map_time_in_force_rejects_unsupported(
        #[values(BybitOrderType::Market, BybitOrderType::Limit)] order_type: BybitOrderType,
        #[values(None, Some(false), Some(true))] post_only: Option<bool>,
        #[values(TimeInForce::Day, TimeInForce::AtTheOpen, TimeInForce::AtTheClose)]
        tif: TimeInForce,
    ) {
        assert_eq!(
            map_time_in_force(order_type, Some(tif), post_only),
            Err(tif)
        );
    }

    #[rstest]
    #[case(Some(TimeInForce::Gtc), Some(BybitTimeInForce::Gtc))]
    #[case(Some(TimeInForce::Gtd), Some(BybitTimeInForce::Gtc))]
    #[case(Some(TimeInForce::Ioc), Some(BybitTimeInForce::Ioc))]
    #[case(Some(TimeInForce::Fok), Some(BybitTimeInForce::Fok))]
    #[case(None, None)]
    fn test_map_time_in_force_preserves_supported(
        #[case] tif: Option<TimeInForce>,
        #[case] expected: Option<BybitTimeInForce>,
        #[values(BybitOrderType::Market, BybitOrderType::Limit)] order_type: BybitOrderType,
        #[values(None, Some(false), Some(true))] post_only: Option<bool>,
    ) {
        let expected = if order_type == BybitOrderType::Market {
            None
        } else if post_only == Some(true) {
            Some(BybitTimeInForce::PostOnly)
        } else {
            expected
        };

        assert_eq!(map_time_in_force(order_type, tif, post_only), Ok(expected));
    }

    #[rstest]
    fn test_parse_price_with_precision_preserves_decimal_value() {
        let price = parse_price_with_precision("9000000.000000001", 9, "test.price").unwrap();

        assert_eq!(price, Price::from("9000000.000000001"));
        assert_eq!(price.precision, 9);
    }

    #[rstest]
    #[case("25.000", 2, "25.00")]
    #[case("9000000.000000001", 9, "9000000.000000001")]
    fn test_parse_quantity_with_precision_preserves_decimal_value(
        #[case] value: &str,
        #[case] precision: u8,
        #[case] expected: &str,
    ) {
        let quantity = parse_quantity_with_precision(value, precision, "test.quantity").unwrap();

        assert_eq!(quantity, Quantity::from(expected));
        assert_eq!(quantity.precision, precision);
    }

    #[rstest]
    #[case::in_range("100.0".to_string(), Some("100.0".to_string()))]
    #[case::at_max(QUANTITY_MAX.to_string(), Some(QUANTITY_MAX.to_string()))]
    #[case::above_max(format!("{QUANTITY_MAX}.5"), None)]
    fn test_parse_max_quantity(#[case] value: String, #[case] expected: Option<String>) {
        let quantity = parse_max_quantity(&value, "test.quantity").unwrap();

        assert_eq!(quantity, expected.as_deref().map(Quantity::from));
    }

    #[rstest]
    #[case::post_only_cross("EC_PostOnlyWillTakeLiquidity", true)]
    #[case::post_only_cross_with_prefix("Order rejected: EC_PostOnlyWillTakeLiquidity", true)]
    #[case::other_reason("EC_OrigClOrdIDDoesNotExist", false)]
    #[case::generic("Order rejected by venue", false)]
    #[case::empty("", false)]
    fn test_bybit_rejection_due_post_only(#[case] reason: &str, #[case] expected: bool) {
        assert_eq!(bybit_rejection_due_post_only(reason), expected);
    }

    #[rstest]
    fn parse_spot_instrument_builds_currency_pair() {
        let json = load_test_json("http_get_instruments_spot.json");
        let response: BybitInstrumentSpotResponse = serde_json::from_str(&json).unwrap();
        let instrument = &response.result.list[0];

        let parsed = parse_spot_instrument(instrument, TS, TS).unwrap();
        match parsed {
            InstrumentAny::CurrencyPair(pair) => {
                assert_eq!(pair.id.to_string(), "BTCUSDT-SPOT.BYBIT");
                assert_eq!(pair.price_increment, Price::from_str("0.1").unwrap());
                assert_eq!(pair.size_increment, Quantity::from_str("0.0001").unwrap());
                assert_eq!(pair.base_currency.code, "BTC");
                assert_eq!(pair.quote_currency.code, "USDT");
                assert_eq!(
                    pair.min_notional,
                    Some(Money::from_decimal(Decimal::new(10, 0), Currency::USDT()).unwrap()),
                );
                assert_eq!(
                    pair.info.as_ref().unwrap().get_bool("margin_trading"),
                    Some(true)
                );
            }
            _ => panic!("expected CurrencyPair"),
        }
    }

    #[rstest]
    fn parse_spot_instrument_forwards_symbol_info() {
        let json = load_test_json("http_get_instruments_spot_xstocks.json");
        let response: BybitInstrumentSpotResponse = serde_json::from_str(&json).unwrap();
        let instrument = &response.result.list[0];

        let parsed = parse_spot_instrument(instrument, TS, TS).unwrap();
        let InstrumentAny::TokenizedAsset(asset) = parsed else {
            panic!("expected TokenizedAsset, was {parsed:?}");
        };

        assert_eq!(asset.id.to_string(), "AAPLUSDT-SPOT.BYBIT");
        assert_eq!(asset.asset_class, AssetClass::Equity);
        assert_eq!(asset.base_currency.code, "AAPL");
        assert_eq!(asset.quote_currency, Currency::USDT());
        assert_eq!(asset.multiplier, Quantity::from(1));

        let info = asset.info.as_ref().unwrap();
        assert_eq!(info.get_bool("margin_trading"), Some(false));
        assert_eq!(info.get_str("symbol_type"), Some("xstocks"));
        assert_eq!(info.get_str("xstock_multiplier"), Some("0.1"));
        assert_eq!(info.len(), 3);
    }

    #[rstest]
    #[case::absent(None, None)]
    #[case::adventure(Some(BybitSymbolType::Adventure), None)]
    #[case::xstocks(Some(BybitSymbolType::Xstocks), Some(AssetClass::Equity))]
    #[case::mstocks(Some(BybitSymbolType::Mstocks), Some(AssetClass::Equity))]
    #[case::unknown(Some(BybitSymbolType::Other), Some(AssetClass::Alternative))]
    fn parse_spot_instrument_selects_tokenized_asset_for_non_crypto(
        #[case] symbol_type: Option<BybitSymbolType>,
        #[case] expected_asset_class: Option<AssetClass>,
    ) {
        let json = load_test_json("http_get_instruments_spot.json");
        let response: BybitInstrumentSpotResponse = serde_json::from_str(&json).unwrap();
        let mut instrument = response.result.list[0].clone();
        instrument.symbol_type = symbol_type;

        let parsed = parse_spot_instrument(&instrument, TS, TS).unwrap();
        match (parsed, expected_asset_class) {
            (InstrumentAny::TokenizedAsset(asset), Some(expected)) => {
                assert_eq!(asset.asset_class, expected);
            }
            (InstrumentAny::CurrencyPair(_), None) => {}
            (other, _) => panic!("unexpected instrument variant: {other:?}"),
        }
    }

    #[rstest]
    #[case::unknown(BybitSymbolType::Other, "1", None, 1)]
    #[case::non_xstock(BybitSymbolType::Adventure, "1", Some("adventure"), 2)]
    #[case::empty_xstock_multiplier(BybitSymbolType::Xstocks, "", Some("xstocks"), 2)]
    fn parse_spot_instrument_omits_inapplicable_symbol_info(
        #[case] symbol_type: BybitSymbolType,
        #[case] xstock_multiplier: &str,
        #[case] expected_symbol_type: Option<&str>,
        #[case] expected_len: usize,
    ) {
        let json = load_test_json("http_get_instruments_spot.json");
        let response: BybitInstrumentSpotResponse = serde_json::from_str(&json).unwrap();
        let mut instrument = response.result.list[0].clone();
        instrument.symbol_type = Some(symbol_type);
        instrument.xstock_multiplier = Some(xstock_multiplier.to_string());

        let parsed = parse_spot_instrument(&instrument, TS, TS).unwrap();
        let info = parsed.info().unwrap();

        assert_eq!(info.get_bool("margin_trading"), Some(true));
        assert_eq!(info.get_str("symbol_type"), expected_symbol_type);
        assert_eq!(info.get("xstock_multiplier"), None);
        assert_eq!(info.len(), expected_len);
    }

    #[rstest]
    #[case(BybitMarginTrading::Both, true)]
    #[case(BybitMarginTrading::UtaOnly, true)]
    #[case(BybitMarginTrading::None, false)]
    #[case(BybitMarginTrading::Other, false)]
    fn parse_spot_instrument_maps_margin_trading(
        #[case] margin_trading: BybitMarginTrading,
        #[case] expected: bool,
    ) {
        let json = load_test_json("http_get_instruments_spot.json");
        let response: BybitInstrumentSpotResponse = serde_json::from_str(&json).unwrap();
        let mut instrument = response.result.list[0].clone();
        instrument.margin_trading = margin_trading;

        let parsed = parse_spot_instrument(&instrument, TS, TS).unwrap();
        match parsed {
            InstrumentAny::CurrencyPair(pair) => {
                assert_eq!(
                    pair.info.as_ref().unwrap().get_bool("margin_trading"),
                    Some(expected)
                );
            }
            _ => panic!("expected CurrencyPair"),
        }
    }

    #[rstest]
    fn parse_linear_perpetual_instrument_builds_crypto_perpetual() {
        let json = load_test_json("http_get_instruments_linear.json");
        let response: BybitInstrumentLinearResponse = serde_json::from_str(&json).unwrap();
        let instrument = &response.result.list[0];

        let parsed = parse_linear_instrument(instrument, TS, TS).unwrap();
        match parsed {
            InstrumentAny::CryptoPerpetual(perp) => {
                assert_eq!(perp.id.to_string(), "BTCUSDT-LINEAR.BYBIT");
                assert!(!perp.is_inverse);
                assert_eq!(perp.price_increment, Price::from_str("0.5").unwrap());
                assert_eq!(perp.size_increment, Quantity::from_str("0.001").unwrap());
                assert_eq!(perp.min_notional, Some(Money::new(5.0, Currency::USDT())),);
                assert!(perp.info.is_none());
            }
            other => panic!("unexpected instrument variant: {other:?}"),
        }
    }

    #[rstest]
    #[case::omitted(None)]
    #[case::empty(Some([].as_slice()))]
    #[case::populated(Some(["ST", "linearTag", "ST", "LinearOther"].as_slice()))]
    fn parse_linear_instrument_forwards_tags(#[case] tags: Option<&[&str]>) {
        let json = load_test_json("http_get_instruments_linear.json");
        let mut payload: serde_json::Value = serde_json::from_str(&json).unwrap();
        if let Some(tags) = tags {
            payload["result"]["list"][0]["tags"] = json!(tags);
        }

        let response: BybitInstrumentLinearResponse = serde_json::from_value(payload).unwrap();
        let instrument = &response.result.list[0];
        let parsed = parse_linear_instrument(instrument, TS, TS).unwrap();

        let expected_tags = tags.map(|tags| {
            tags.iter()
                .map(|tag| (*tag).to_string())
                .collect::<Vec<_>>()
        });

        let expected_value = tags.map(|tags| json!(tags));

        assert_eq!(instrument.tags, expected_tags);
        assert_eq!(
            parsed.info().and_then(|info| info.get("tags")),
            expected_value.as_ref(),
        );
        assert_eq!(parsed.info().map(|info| info.len()), tags.map(|_| 1));
    }

    #[rstest]
    #[case::perpetual(BybitContractType::LinearPerpetual)]
    #[case::future(BybitContractType::LinearFutures)]
    fn parse_linear_instrument_forwards_symbol_info(#[case] contract_type: BybitContractType) {
        let json = load_test_json("http_get_instruments_linear_symbol_type.json");
        let response: BybitInstrumentLinearResponse = serde_json::from_str(&json).unwrap();
        let mut instrument = response.result.list[0].clone();
        instrument.contract_type = contract_type;

        let parsed = parse_linear_instrument(&instrument, TS, TS).unwrap();
        let info = match (contract_type, parsed) {
            (BybitContractType::LinearPerpetual, InstrumentAny::PerpetualContract(perp)) => {
                perp.info.unwrap()
            }
            (BybitContractType::LinearFutures, InstrumentAny::CryptoFuture(future)) => {
                future.info.unwrap()
            }
            (_, other) => panic!("unexpected instrument variant: {other:?}"),
        };

        assert_eq!(info.get_str("symbol_type"), Some("stock"));
        assert_eq!(info.get_str("full_name"), Some("Advanced Micro Devices"));
        assert_eq!(info.get_str("market_region"), Some("US"));
        assert_eq!(info.get("tags"), Some(&json!([])));
        assert_eq!(info.len(), 4);
    }

    #[rstest]
    #[case::stock(BybitSymbolType::Stock, "AMD", Some("AMD"), AssetClass::Equity)]
    #[case::etf(BybitSymbolType::Etf, "ARKK", Some("ARKK"), AssetClass::Equity)]
    #[case::commodity(BybitSymbolType::Commodity, "XAU", None, AssetClass::Commodity)]
    #[case::forex(BybitSymbolType::Forex, "EURUSD", None, AssetClass::FX)]
    #[case::unknown(BybitSymbolType::Other, "NEWTHING", None, AssetClass::Alternative)]
    fn parse_linear_tradfi_perpetual_builds_perpetual_contract(
        #[case] symbol_type: BybitSymbolType,
        #[case] base_coin: &str,
        #[case] underlying_ticker: Option<&str>,
        #[case] expected_asset_class: AssetClass,
    ) {
        let json = load_test_json("http_get_instruments_linear_symbol_type.json");
        let response: BybitInstrumentLinearResponse = serde_json::from_str(&json).unwrap();
        let mut instrument = response.result.list[0].clone();
        instrument.symbol_type = Some(symbol_type);
        instrument.base_coin = Ustr::from(base_coin);
        instrument.underlying_ticker = underlying_ticker.map(str::to_string);

        let parsed = parse_linear_instrument(&instrument, TS, TS).unwrap();
        let InstrumentAny::PerpetualContract(perp) = parsed else {
            panic!("expected PerpetualContract, was {parsed:?}");
        };

        assert_eq!(perp.id.to_string(), "AMDSTOCKUSDT-LINEAR.BYBIT");
        assert_eq!(perp.underlying.as_str(), base_coin);
        assert_eq!(perp.asset_class, expected_asset_class);
        assert_eq!(perp.base_currency, None);
        assert_eq!(perp.quote_currency, Currency::USDT());
        assert_eq!(perp.settlement_currency, Currency::USDT());
        assert!(!perp.is_inverse);
        assert_eq!(perp.price_increment, Price::from("0.01"));
        assert_eq!(perp.size_increment, Quantity::from("0.001"));
        assert_eq!(perp.min_notional, Some(Money::new(1.0, Currency::USDT())));
    }

    #[rstest]
    fn parse_linear_tradfi_perpetual_uses_underlying_ticker_over_base_coin() {
        let json = load_test_json("http_get_instruments_linear_symbol_type.json");
        let response: BybitInstrumentLinearResponse = serde_json::from_str(&json).unwrap();
        let instrument = &response.result.list[0];

        let parsed = parse_linear_instrument(instrument, TS, TS).unwrap();
        let InstrumentAny::PerpetualContract(perp) = parsed else {
            panic!("expected PerpetualContract, was {parsed:?}");
        };

        assert_eq!(instrument.base_coin.as_str(), "AMDSTOCK");
        assert_eq!(perp.underlying.as_str(), "AMD");
    }

    #[rstest]
    #[case::innovation(Some(BybitSymbolType::Innovation))]
    #[case::absent(None)]
    fn parse_linear_crypto_perpetual_keeps_crypto_perpetual(
        #[case] symbol_type: Option<BybitSymbolType>,
    ) {
        let json = load_test_json("http_get_instruments_linear.json");
        let response: BybitInstrumentLinearResponse = serde_json::from_str(&json).unwrap();
        let mut instrument = response.result.list[0].clone();
        instrument.symbol_type = symbol_type;

        let parsed = parse_linear_instrument(&instrument, TS, TS).unwrap();

        assert!(
            matches!(parsed, InstrumentAny::CryptoPerpetual(_)),
            "expected CryptoPerpetual, was {parsed:?}"
        );
    }

    #[rstest]
    fn parse_inverse_perpetual_instrument_builds_inverse_perpetual() {
        let json = load_test_json("http_get_instruments_inverse.json");
        let response: BybitInstrumentInverseResponse = serde_json::from_str(&json).unwrap();
        let instrument = &response.result.list[0];

        let parsed = parse_inverse_instrument(instrument, TS, TS).unwrap();
        match parsed {
            InstrumentAny::CryptoPerpetual(perp) => {
                assert_eq!(perp.id.to_string(), "BTCUSD-INVERSE.BYBIT");
                assert!(perp.is_inverse);
                assert_eq!(perp.price_increment, Price::from_str("0.5").unwrap());
                assert_eq!(perp.size_increment, Quantity::from_str("1").unwrap());
                assert!(perp.min_notional.is_none());
                assert!(perp.info.is_none());
            }
            other => panic!("unexpected instrument variant: {other:?}"),
        }
    }

    #[rstest]
    #[case::omitted(None)]
    #[case::empty(Some([].as_slice()))]
    #[case::populated(Some(["inverseTag", "ST", "InverseOther", "inverseTag"].as_slice()))]
    fn parse_inverse_instrument_forwards_tags(#[case] tags: Option<&[&str]>) {
        let json = load_test_json("http_get_instruments_inverse.json");
        let mut payload: serde_json::Value = serde_json::from_str(&json).unwrap();
        if let Some(tags) = tags {
            payload["result"]["list"][0]["tags"] = json!(tags);
        }

        let response: BybitInstrumentInverseResponse = serde_json::from_value(payload).unwrap();
        let instrument = &response.result.list[0];
        let parsed = parse_inverse_instrument(instrument, TS, TS).unwrap();

        let expected_tags = tags.map(|tags| {
            tags.iter()
                .map(|tag| (*tag).to_string())
                .collect::<Vec<_>>()
        });

        let expected_value = tags.map(|tags| json!(tags));

        assert_eq!(instrument.tags, expected_tags);
        assert_eq!(
            parsed.info().and_then(|info| info.get("tags")),
            expected_value.as_ref(),
        );
        assert_eq!(parsed.info().map(|info| info.len()), tags.map(|_| 1));
    }

    #[rstest]
    #[case::perpetual(BybitContractType::InversePerpetual)]
    #[case::future(BybitContractType::InverseFutures)]
    fn parse_inverse_instrument_forwards_symbol_info(#[case] contract_type: BybitContractType) {
        let json = load_test_json("http_get_instruments_inverse_symbol_type.json");
        let response: BybitInstrumentInverseResponse = serde_json::from_str(&json).unwrap();
        let mut instrument = response.result.list[0].clone();
        instrument.contract_type = contract_type;

        let parsed = parse_inverse_instrument(&instrument, TS, TS).unwrap();
        let info = match (contract_type, parsed) {
            (BybitContractType::InversePerpetual, InstrumentAny::CryptoPerpetual(perp)) => {
                perp.info.unwrap()
            }
            (BybitContractType::InverseFutures, InstrumentAny::CryptoFuture(future)) => {
                future.info.unwrap()
            }
            (_, other) => panic!("unexpected instrument variant: {other:?}"),
        };

        assert_eq!(info.get_str("symbol_type"), Some("commodity"));
        assert_eq!(info.len(), 1);
    }

    #[rstest]
    fn parse_option_instrument_builds_crypto_option() {
        let json = load_test_json("http_get_instruments_option.json");
        let response: BybitInstrumentOptionResponse = serde_json::from_str(&json).unwrap();
        let instrument = &response.result.list[0];

        let parsed = parse_option_instrument(instrument, TS, TS).unwrap();
        match parsed {
            InstrumentAny::CryptoOption(option) => {
                assert_eq!(option.id.to_string(), "ETH-26JUN26-16000-P-OPTION.BYBIT");
                assert_eq!(option.underlying.code, "ETH");
                assert_eq!(option.strike_currency.code, "USDC");
                assert_eq!(option.quote_currency.code, "USDC");
                assert_eq!(option.settlement_currency.code, "USDC");
                assert!(!option.is_inverse);
                assert_eq!(option.option_kind, OptionKind::Put);
                assert_eq!(option.exercise_style, Some(ExerciseStyle::European));
                assert_eq!(option.settlement_type, Some(SettlementType::Cash));
                assert_eq!(option.price_precision, 1);
                assert_eq!(option.price_increment, Price::from_str("0.1").unwrap());
                assert_eq!(option.size_precision, 0);
                assert_eq!(option.size_increment, Quantity::from_str("1").unwrap());
                assert_eq!(option.lot_size, Quantity::from_str("1").unwrap());
            }
            other => panic!("unexpected instrument variant: {other:?}"),
        }
    }

    #[rstest]
    #[case::eth(
        "http_get_instruments_option_eth_price_steps.json", "ETH-24SEP27-7000-C-USDT",
        (OptionKind::Call, dec!(7000)), dec!(0.1), 2, dec!(0.01), ("5", "0.01")
    )]
    #[case::btc(
        "http_get_instruments_option_btc_price_steps.json", "BTC-25DEC26-47500-P-USDT",
        (OptionKind::Put, dec!(47500)), dec!(5), 0, dec!(1), ("100", "1")
    )]
    fn parse_option_instrument_preserves_price_steps(
        #[case] fixture: &str,
        #[case] symbol: &str,
        #[case] contract: (OptionKind, Decimal),
        #[case] scalar_tick: Decimal,
        #[case] precision: u8,
        #[case] min_price: Decimal,
        #[case] fine_band: (&str, &str),
    ) {
        let response: BybitInstrumentOptionResponse =
            serde_json::from_str(&load_test_json(fixture)).unwrap();
        let parsed = parse_option_instrument(&response.result.list[0], TS, TS).unwrap();

        let InstrumentAny::CryptoOption(option) = parsed else {
            panic!("expected Bybit crypto option");
        };

        let (threshold, fine_tick) = fine_band;
        let coarse_tick = scalar_tick.to_string();
        let expected_steps = json!([
            {"min": "0", "max": threshold, "tickSize": fine_tick},
            {"min": threshold, "max": "", "tickSize": coarse_tick},
        ]);

        assert_eq!(option.id.to_string(), format!("{symbol}-OPTION.BYBIT"));
        assert_eq!(option.raw_symbol.as_str(), symbol);
        assert_eq!(option.option_kind, contract.0);
        assert_eq!(option.strike_price.as_decimal(), contract.1);
        assert_eq!(option.quote_currency, Currency::USDT());
        assert_eq!(option.settlement_currency, Currency::USDT());
        assert_eq!(option.min_price.unwrap().as_decimal(), min_price);
        assert_eq!(option.price_increment.as_decimal(), scalar_tick);
        assert_eq!(option.price_increment.precision, precision);
        assert_eq!(option.price_precision, precision);
        assert_eq!(
            option.info.unwrap().get("tick_size_steps"),
            Some(&expected_steps)
        );
    }

    #[rstest]
    fn parse_option_instrument_ignores_non_semantic_price_step_padding() {
        let mut definition = eth_option_definition();
        let steps = definition.price_filter.tick_size_step.as_mut().unwrap();
        let threshold = "5.0000000000000000000000000000000000";
        steps[0].max = threshold.to_string();
        steps[0].tick_size = "0.0100000000000000000000000000000000".to_string();
        steps[1].min = threshold.to_string();

        let instrument = parse_option_instrument(&definition, TS, TS).unwrap();

        assert_eq!(instrument.price_precision(), 2);
        assert_eq!(
            instrument.info().unwrap().get("tick_size_steps"),
            Some(&json!([
                {"min": "0", "max": "5", "tickSize": "0.01"},
                {"min": "5", "max": "", "tickSize": "0.1"},
            ]))
        );
    }

    #[rstest]
    #[case::omitted(None)]
    #[case::empty(Some(json!([])))]
    #[case::null(Some(serde_json::Value::Null))]
    fn parse_option_instrument_falls_back_to_scalar(#[case] steps: Option<serde_json::Value>) {
        let json = load_test_json("http_get_instruments_option.json");
        let mut payload: serde_json::Value = serde_json::from_str(&json).unwrap();
        if let Some(steps) = steps {
            payload["result"]["list"][0]["priceFilter"]["tickSizeStep"] = steps;
        }

        let response: BybitInstrumentOptionResponse = serde_json::from_value(payload).unwrap();
        let instrument = parse_option_instrument(&response.result.list[0], TS, TS).unwrap();

        assert_eq!(instrument.price_increment().as_decimal(), dec!(0.1));
        assert_eq!(instrument.price_precision(), 1);
        assert_eq!(instrument.info(), None);
    }

    #[rstest]
    #[case::gap("5", "", "5.1", "0.1")]
    #[case::overlap("5", "", "4.9", "0.1")]
    #[case::empty_first_band("0", "", "0", "0.1")]
    #[case::unbounded_before_last("", "", "5", "0.1")]
    #[case::zero_tick("5", "", "5", "0")]
    #[case::invalid_tick("5", "", "5", "not-a-tick")]
    #[case::unrepresentable_tick("5", "", "5", "0.00000000000000001")]
    fn parse_option_instrument_rejects_invalid_price_steps(
        #[case] first_max: &str,
        #[case] last_max: &str,
        #[case] last_min: &str,
        #[case] last_tick: &str,
    ) {
        let mut definition = eth_option_definition();
        let steps = definition.price_filter.tick_size_step.as_mut().unwrap();
        steps[0].max = first_max.to_string();
        steps[1].max = last_max.to_string();
        steps[1].min = last_min.to_string();
        steps[1].tick_size = last_tick.to_string();

        let result = parse_option_instrument(&definition, TS, TS);

        assert!(result.unwrap_err().to_string().contains("tickSizeStep"));
    }

    #[rstest]
    fn parse_option_instrument_keeps_scalar_navigation() {
        let instrument = eth_option_instrument(TS);
        let exact = Price::from("4.79");
        let scalar = instrument.make_price_from_decimal(dec!(4.79));
        let ask = instrument
            .next_price_from_decimal(OrderSide::Sell, dec!(5.01), 0)
            .unwrap();

        assert_eq!(exact.precision, instrument.price_precision());
        assert_eq!(exact.as_decimal(), dec!(4.79));
        assert_eq!(scalar.as_decimal(), dec!(4.8));
        assert_eq!(ask.as_decimal(), dec!(5.1));
    }

    #[rstest]
    fn parse_http_option_book_preserves_adjacent_prices() {
        let instrument = eth_option_instrument(TS);
        let json = load_test_json("http_get_orderbook.json");
        let mut response: BybitOrderbookResponse = serde_json::from_str(&json).unwrap();
        response.result.b = vec![["4.99".to_string(), "1.5".to_string()]];
        response.result.a = vec![["5.000".to_string(), "2.2".to_string()]];

        let deltas = parse_orderbook(&response.result, &instrument, Some(TS)).unwrap();
        let bid = deltas.deltas[1].order;
        let ask = deltas.deltas[2].order;

        assert_eq!(deltas.instrument_id, instrument.id());
        assert_eq!(deltas.deltas.len(), 3);
        assert_eq!(bid.price.as_decimal(), dec!(4.99));
        assert_eq!(ask.price.as_decimal(), dec!(5));
        assert_eq!(bid.price.precision, 2);
        assert_eq!(ask.price.precision, 2);
        assert_eq!(bid.size.as_decimal(), dec!(1.5));
        assert_eq!(ask.size.as_decimal(), dec!(2.2));
    }

    #[rstest]
    #[case::below_scalar_tick("0.01", dec!(0.01))]
    #[case::fine_band("4.79", dec!(4.79))]
    #[case::excess_padding("4.7900000000000000000000000000000000", dec!(4.79))]
    #[case::beyond_order_precision("4.795", dec!(4.795))]
    fn parse_http_option_reports_preserve_prices(#[case] price: &str, #[case] expected: Decimal) {
        let instrument = eth_option_instrument(TS);
        let account_id = AccountId::new("BYBIT-001");

        let json = load_test_json("http_get_executions.json");
        let mut response: BybitTradeHistoryResponse = serde_json::from_str(&json).unwrap();
        let execution = &mut response.result.list[0];
        execution.exec_price = price.to_string();
        let fill = parse_fill_report(execution, account_id, &instrument, TS).unwrap();

        let json = load_test_json("http_get_orders_realtime_tp_sl.json");
        let mut response: BybitOpenOrdersResponse = serde_json::from_str(&json).unwrap();
        let order = &mut response.result.list[0];
        order.price = price.to_string();
        order.avg_price = Some("4.79125".to_string());
        let order = parse_order_status_report(order, &instrument, account_id, TS).unwrap();

        assert_eq!(fill.instrument_id, instrument.id());
        assert_eq!(fill.last_px.as_decimal(), expected);
        assert_eq!(order.instrument_id, instrument.id());
        assert_eq!(order.price.unwrap().as_decimal(), expected);
        assert_eq!(order.avg_px, Some(dec!(4.79125)));
    }

    #[rstest]
    fn parse_option_public_trades_keep_exact_instrument_precision() {
        let instrument = eth_option_instrument(TS);
        let json = load_test_json("http_get_trades_recent.json");
        let mut response: BybitTradesResponse = serde_json::from_str(&json).unwrap();
        let rest_trade = &mut response.result.list[0];
        rest_trade.symbol = instrument.raw_symbol().inner();
        rest_trade.size = "0.5".to_string();
        let json = load_test_json("ws_public_trade.json");
        let mut message: BybitWsTradeMsg = serde_json::from_str(&json).unwrap();
        let ws_trade = &mut message.data[0];
        ws_trade.s = instrument.raw_symbol().inner();
        ws_trade.v = "0.5".to_string();
        let mut metadata = Vec::new();

        for (wire, expected) in [
            ("4.7900", dec!(4.79)),
            ("5.1", dec!(5.10)),
            ("0.01", dec!(0.01)),
        ] {
            rest_trade.price = wire.to_string();
            ws_trade.p = wire.to_string();

            for tick in [
                parse_trade_tick(rest_trade, &instrument, Some(TS)).unwrap(),
                parse_ws_trade_tick(ws_trade, &instrument, TS).unwrap(),
            ] {
                assert_eq!(tick.instrument_id, instrument.id());
                assert_eq!(tick.price.as_decimal(), expected);
                assert_eq!(tick.price.precision, 2);
                assert_eq!(tick.size.as_decimal(), dec!(0.5));
                metadata.push(TradeTick::get_metadata(
                    &tick.instrument_id,
                    tick.price.precision,
                    tick.size.precision,
                ));
            }
        }

        assert!(metadata.windows(2).all(|pair| pair[0] == pair[1]));
        rest_trade.price = "4.795".to_string();
        ws_trade.p = "4.795".to_string();
        let historical = parse_trade_tick(rest_trade, &instrument, Some(TS)).unwrap();
        assert_eq!(historical.price.as_decimal(), dec!(4.795));
        assert_eq!(historical.price.precision, 3);
        assert_eq!(
            parse_ws_trade_tick(ws_trade, &instrument, TS)
                .unwrap_err()
                .to_string(),
            "option trade.p='4.795' exceeds price precision 2"
        );
    }

    #[rstest]
    fn parse_usdc_option_with_usd_strike() {
        let json = load_test_json("http_get_instruments_option_symbol_id.json");
        let response: BybitInstrumentOptionResponse = serde_json::from_str(&json).unwrap();

        let parsed = parse_option_instrument(&response.result.list[0], TS, TS).unwrap();

        assert_eq!(parsed.strike_currency(), Some(Currency::USD()));
        assert_eq!(parsed.quote_currency(), Currency::USDC());
        assert_eq!(parsed.settlement_currency(), Currency::USDC());
    }

    #[rstest]
    fn test_extract_base_coin_from_option_symbol() {
        assert_eq!(extract_base_coin("BTC-27MAR26-70000-P"), "BTC");
        assert_eq!(extract_base_coin("ETH-26JUN26-16000-C"), "ETH");
        assert_eq!(extract_base_coin("SOL-30MAR26-200-P-USDT"), "SOL");
        assert_eq!(extract_base_coin("BTC"), "BTC");
    }

    #[rstest]
    fn test_extract_base_coin_from_nautilus_option_symbol() {
        // After extract_raw_symbol strips the "-OPTION" suffix
        let raw = extract_raw_symbol("BTC-27MAR26-70000-P-USDT-OPTION");
        assert_eq!(extract_base_coin(raw), "BTC");
    }

    #[rstest]
    fn parse_http_trade_into_trade_tick() {
        let instrument = linear_instrument();
        let json = load_test_json("http_get_trades_recent.json");
        let response: BybitTradesResponse = serde_json::from_str(&json).unwrap();
        let trade = &response.result.list[0];

        let tick = parse_trade_tick(trade, &instrument, Some(TS)).unwrap();

        assert_eq!(tick.instrument_id, instrument.id());
        assert_eq!(tick.price, instrument.make_price(27450.50));
        assert_eq!(tick.size, instrument.make_qty(0.005, None));
        assert_eq!(tick.aggressor_side, AggressorSide::Buy);
        assert_eq!(
            tick.trade_id.to_string(),
            "a905d5c3-1ed0-4f37-83e4-9c73a2fe2f01"
        );
        assert_eq!(tick.ts_event, UnixNanos::new(1_709_891_679_000_000_000));
    }

    #[rstest]
    fn parse_kline_into_bar() {
        let instrument = linear_instrument();
        let json = load_test_json("http_get_klines_linear.json");
        let response: BybitKlinesResponse = serde_json::from_str(&json).unwrap();
        let kline = &response.result.list[0];

        let bar_type = BarType::new(
            instrument.id(),
            BarSpecification::new(1, BarAggregation::Minute, PriceType::Last),
            AggregationSource::External,
        );

        let bar = parse_kline_bar(kline, &instrument, bar_type, false, Some(TS)).unwrap();

        assert_eq!(bar.bar_type.to_string(), bar_type.to_string());
        assert_eq!(bar.open, instrument.make_price(27450.0));
        assert_eq!(bar.high, instrument.make_price(27460.0));
        assert_eq!(bar.low, instrument.make_price(27440.0));
        assert_eq!(bar.close, instrument.make_price(27455.0));
        assert_eq!(bar.volume, instrument.make_qty(123.45, None));
        assert_eq!(bar.ts_event, UnixNanos::new(1_709_891_679_000_000_000));
        assert_eq!(bar.ts_init, TS);
    }

    #[rstest]
    fn test_parse_monthly_kline() {
        let instrument = linear_instrument();
        let json = load_test_json("http_get_klines_linear.json");
        let mut response: BybitKlinesResponse = serde_json::from_str(&json).unwrap();
        let kline = &mut response.result.list[0];
        kline.start = "1675209600000".to_string();
        let bar_type = BarType::from("BTCUSDT-LINEAR.BYBIT-1-MONTH-LAST-EXTERNAL");

        let bar = parse_kline_bar(kline, &instrument, bar_type, true, None).unwrap();

        let close = UnixNanos::from_millis(1_677_628_800_000);
        assert_eq!(bar.ts_event, close);
        assert_eq!(bar.ts_init, close);
    }

    #[rstest]
    fn parse_http_position_short_into_position_status_report() {
        use crate::http::models::BybitPositionListResponse;

        let json = load_test_json("http_get_positions.json");
        let response: BybitPositionListResponse = serde_json::from_str(&json).unwrap();

        // Get the short position (ETHUSDT, side="Sell", size="5.0")
        let short_position = &response.result.list[1];
        assert_eq!(short_position.symbol, "ETHUSDT");
        assert_eq!(short_position.side, BybitPositionSide::Sell);

        // Create ETHUSDT instrument for parsing
        let eth_json = load_test_json("http_get_instruments_linear.json");
        let eth_response: BybitInstrumentLinearResponse = serde_json::from_str(&eth_json).unwrap();
        let eth_def = &eth_response.result.list[1]; // ETHUSDT is second in the list
        let eth_instrument = parse_linear_instrument(eth_def, TS, TS).unwrap();

        let account_id = AccountId::new("BYBIT-001");
        let report =
            parse_position_status_report(short_position, account_id, &eth_instrument, TS).unwrap();

        // Verify short position is correctly parsed
        assert_eq!(report.account_id, account_id);
        assert_eq!(report.instrument_id.symbol.as_str(), "ETHUSDT-LINEAR");
        assert_eq!(report.position_side, PositionSide::Short);
        assert_eq!(report.quantity, eth_instrument.make_qty(5.0, None));
        assert_eq!(
            report.avg_px_open,
            Some(Decimal::try_from(3000.00).unwrap())
        );
        assert_eq!(report.ts_last, UnixNanos::new(1_697_673_700_112_000_000));
    }

    #[rstest]
    fn parse_http_position_preserves_decimal_quantity() {
        use crate::http::models::BybitPositionListResponse;

        let json = load_test_json("http_get_positions.json");
        let response: BybitPositionListResponse = serde_json::from_str(&json).unwrap();
        let mut position = response.result.list[0].clone();
        position.size = "9000000.000000001".to_string();

        let json = load_test_json("http_get_instruments_linear.json");
        let response: BybitInstrumentLinearResponse = serde_json::from_str(&json).unwrap();
        let mut definition = response.result.list[0].clone();
        definition.lot_size_filter.qty_step = "0.000000001".to_string();
        let instrument = parse_linear_instrument(&definition, TS, TS).unwrap();

        let report =
            parse_position_status_report(&position, AccountId::new("BYBIT-001"), &instrument, TS)
                .unwrap();

        assert_eq!(report.quantity, Quantity::from("9000000.000000001"));
        assert_eq!(report.quantity.precision, 9);
    }

    #[rstest]
    #[case::linear(
        "linear", "ETHUSDT-LINEAR.BYBIT", "0.01", dec!(1391.01),
        1_796_466_965_187_000_000, ["0", "0"],
    )]
    #[case::option(
        "option", "ETH-7DEC26-1200-P-USDT-OPTION.BYBIT", "0.1", dec!(10.1),
        1_796_466_965_190_000_000, ["", ""],
    )]
    fn parse_portfolio_margin_position_from_rest_and_websocket(
        #[case] product: &str,
        #[case] expected_instrument: &str,
        #[case] expected_quantity: &str,
        #[case] expected_entry: Decimal,
        #[case] expected_timestamp: u64,
        #[case] expected_ws_margins: [&str; 2],
    ) {
        use crate::{
            http::models::BybitPositionListResponse,
            websocket::{
                messages::BybitWsAccountPositionMsg, parse::parse_ws_position_status_report,
            },
        };

        let http: BybitPositionListResponse = serde_json::from_str(&load_test_json(&format!(
            "http_get_positions_portfolio_margin_{product}.json",
        )))
        .unwrap();
        let ws: BybitWsAccountPositionMsg = serde_json::from_str(&load_test_json(&format!(
            "ws_account_position_portfolio_margin_{product}.json",
        )))
        .unwrap();
        let http_position = &http.result.list[0];
        let ws_position = &ws.data[0];
        let instrument = if ws_position.category == BybitProductType::Option {
            let instruments: BybitInstrumentOptionResponse =
                serde_json::from_str(&load_test_json("http_get_instruments_option.json")).unwrap();
            let mut definition = instruments.result.list[0].clone();
            definition.symbol = http_position.symbol;
            definition.quote_coin = Ustr::from("USDT");
            definition.settle_coin = Ustr::from("USDT");
            definition.lot_size_filter.qty_step = "0.1".to_string();
            definition.lot_size_filter.min_order_qty = "0.1".to_string();
            parse_option_instrument(&definition, TS, TS).unwrap()
        } else {
            let instruments: BybitInstrumentLinearResponse =
                serde_json::from_str(&load_test_json("http_get_instruments_linear.json")).unwrap();
            let definition = instruments
                .result
                .list
                .iter()
                .find(|definition| definition.symbol == http_position.symbol)
                .unwrap();
            parse_linear_instrument(definition, TS, TS).unwrap()
        };

        let account_id = AccountId::from("BYBIT-001");

        let http_report =
            parse_position_status_report(http_position, account_id, &instrument, TS).unwrap();
        let ws_report =
            parse_ws_position_status_report(ws_position, account_id, &instrument, TS).unwrap();

        assert_eq!(http_position.symbol, ws_position.symbol);
        assert!(http_position.leverage.is_empty());
        assert!(http_position.liq_price.is_empty());
        assert!(http_position.position_im.is_empty());
        assert!(http_position.position_mm.is_empty());
        assert!(ws_position.leverage.is_empty());
        assert!(ws_position.liq_price.is_empty());
        assert_eq!(
            [
                ws_position.position_im.as_str(),
                ws_position.position_mm.as_str()
            ],
            expected_ws_margins,
        );

        for report in [http_report, ws_report] {
            assert_eq!(report.account_id, account_id);
            assert_eq!(
                report.instrument_id,
                InstrumentId::from(expected_instrument)
            );
            assert_eq!(report.position_side, PositionSide::Long);
            assert_eq!(report.quantity, Quantity::from(expected_quantity));
            assert_eq!(report.avg_px_open, Some(expected_entry));
            assert_eq!(report.liquidation_price, None);
            assert_eq!(report.venue_position_id, None);
            assert_eq!(report.ts_last, UnixNanos::new(expected_timestamp));
            assert_eq!(report.ts_init, TS);
        }
    }

    #[rstest]
    fn parse_http_order_iv_closed_reconciles() {
        let json = load_test_json("http_get_instruments_option.json");
        let response: BybitInstrumentOptionResponse = serde_json::from_str(&json).unwrap();
        let mut definition = response.result.list[0].clone();
        definition.symbol = Ustr::from("ETH-18NOV26-1810-C-USDT");
        definition.quote_coin = Ustr::from("USDT");
        definition.settle_coin = Ustr::from("USDT");
        definition.options_type = BybitOptionType::Call;
        definition.lot_size_filter.qty_step = "0.1".to_string();
        definition.lot_size_filter.min_order_qty = "0.1".to_string();
        let instrument = parse_option_instrument(&definition, TS, TS).unwrap();
        let json = load_test_json("http_get_order_iv_canceled.json");
        let raw: BybitOrder = serde_json::from_str(&json).unwrap();
        let account_id = AccountId::from("BYBIT-001");
        let report = parse_order_status_report(&raw, &instrument, account_id, TS).unwrap();
        let mut initialized = OrderInitializedSpec::builder()
            .instrument_id(report.instrument_id)
            .client_order_id(report.client_order_id.unwrap())
            .order_type(report.order_type)
            .order_side(report.order_side.unwrap())
            .quantity(report.quantity)
            .time_in_force(report.time_in_force)
            .post_only(report.post_only)
            .reconciliation(true)
            .build();
        initialize_external_order_price(&mut initialized, &report, false);
        let event = OrderEventAny::Initialized(initialized);
        let mut order = OrderAny::from_events(vec![event]).unwrap();
        let events =
            generate_external_order_status_events(&order, &report, &account_id, &instrument, TS);
        for event in events {
            order.apply(event).unwrap();
        }

        assert_eq!(raw.order_iv.as_deref(), Some("0.2"));
        assert_eq!(raw.place_type.as_str(), "iv");
        assert_eq!(report.price, None);
        assert_eq!(report.avg_px, None);
        assert_eq!(order.order_type(), OrderType::Limit);
        assert_eq!(order.status(), OrderStatus::Canceled);
        assert_eq!(order.quantity(), Quantity::from("0.1"));
        assert_eq!(order.filled_qty(), Quantity::from("0.0"));
        assert_eq!(order.price(), Some(Price::zero(0)));
        assert_eq!(
            order.tags(),
            Some([Ustr::from(RECONCILIATION_PRICE_UNKNOWN_TAG)].as_slice())
        );
    }

    #[rstest]
    fn parse_http_order_partially_filled_rejected_maps_to_canceled() {
        use crate::http::models::BybitOrderHistoryResponse;

        let instrument = linear_instrument();
        let json = load_test_json("http_get_order_partially_filled_rejected.json");
        let response: BybitOrderHistoryResponse = serde_json::from_str(&json).unwrap();
        let order = &response.result.list[0];
        let account_id = AccountId::new("BYBIT-001");

        let report = parse_order_status_report(order, &instrument, account_id, TS).unwrap();

        // Verify that Bybit "Rejected" status with fills is mapped to Canceled, not Rejected
        assert_eq!(report.order_status, OrderStatus::Canceled);
        assert_eq!(report.filled_qty, instrument.make_qty(0.005, None));
        assert_eq!(
            report.client_order_id.as_ref().unwrap().to_string(),
            "O-20251001-164609-APEX-000-49"
        );
        assert_eq!(report.cancel_reason.as_deref(), Some("INSUFFICIENT_MARGIN"));
    }

    // The post-only row is a redacted Bybit demo history capture, and the other rows are
    // synthetic variants of that envelope, including the reported reduce-only rejection text
    // and a rejected order whose rejectReason is the EC_NoError sentinel
    #[rstest]
    fn replay_rejected_order_history_keeps_venue_reason() {
        use nautilus_execution::reconciliation::generate_reconciliation_order_events;
        use nautilus_model::events::OrderEventAny;

        use crate::http::models::BybitOrderHistoryResponse;

        let instrument = linear_instrument();
        let json = load_test_json("http_get_orders_history_rejected.json");
        let response: BybitOrderHistoryResponse = serde_json::from_str(&json).unwrap();
        let orders = &response.result.list;

        let post_only = history_report(orders, &instrument, "post-only-reject");
        assert_eq!(post_only.order_status, OrderStatus::Rejected);
        assert!(post_only.post_only);
        assert_replayed_rejection(
            &post_only,
            &instrument,
            "EC_PostOnlyWillTakeLiquidity",
            true,
        );

        let reduce_only = history_report(orders, &instrument, "reduce-only-reject");
        assert_eq!(reduce_only.order_status, OrderStatus::Rejected);
        assert_replayed_rejection(
            &reduce_only,
            &instrument,
            "current position is zero, cannot fix reduce-only order qty",
            false,
        );

        let omitted = history_report(orders, &instrument, "omitted-reject");
        assert_eq!(omitted.order_status, OrderStatus::Rejected);
        assert_replayed_rejection(&omitted, &instrument, "venue omitted rejectReason", false);

        let rejected_no_error = history_report(orders, &instrument, "rejected-no-error");
        assert_eq!(rejected_no_error.order_status, OrderStatus::Rejected);
        assert_replayed_rejection(
            &rejected_no_error,
            &instrument,
            "venue omitted rejectReason",
            false,
        );

        let filled = history_report(orders, &instrument, "filled-no-error");
        assert_eq!(filled.order_status, OrderStatus::Filled);
        assert_eq!(filled.cancel_reason, None);

        let user_cancel = history_report(orders, &instrument, "user-cancel");
        assert_eq!(user_cancel.order_status, OrderStatus::Canceled);
        assert_eq!(user_cancel.cancel_reason, None);
        let order = submitted_limit(&user_cancel, &instrument);
        let events = generate_reconciliation_order_events(
            &order,
            &user_cancel,
            Some(&instrument),
            UnixNanos::from(2_000),
        );

        let canceled = events.iter().find_map(|event| match event {
            OrderEventAny::Canceled(canceled) => Some(*canceled),
            _ => None,
        });

        let canceled = canceled.expect("reconciliation did not emit OrderCanceled");
        assert_eq!(canceled.reason, None);
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, OrderEventAny::Rejected(_)))
        );
    }

    fn history_report(
        orders: &[crate::http::models::BybitOrder],
        instrument: &InstrumentAny,
        link_id: &str,
    ) -> OrderStatusReport {
        let order = orders
            .iter()
            .find(|order| order.order_link_id.as_str() == link_id)
            .unwrap_or_else(|| panic!("missing history row {link_id}"));
        parse_order_status_report(order, instrument, AccountId::new("BYBIT-001"), TS).unwrap()
    }

    fn submitted_limit(report: &OrderStatusReport, instrument: &InstrumentAny) -> OrderAny {
        use nautilus_model::orders::builder::OrderTestBuilder;

        let instrument_id = instrument.id();
        let client_order_id = report.client_order_id.expect("history row has orderLinkId");
        let side = report.order_side.expect("history row has a side");
        let price = report.price.expect("history row has a price");
        OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument_id)
            .client_order_id(client_order_id)
            .side(side)
            .quantity(report.quantity)
            .price(price)
            .submit(true)
            .build()
    }

    fn assert_replayed_rejection(
        report: &OrderStatusReport,
        instrument: &InstrumentAny,
        reason: &str,
        due_post_only: bool,
    ) {
        use nautilus_execution::reconciliation::{
            generate_external_order_status_events, generate_reconciliation_order_events,
        };
        use nautilus_model::events::OrderEventAny;

        let order = submitted_limit(report, instrument);
        let ts_now = UnixNanos::from(2_000);
        let cached = generate_reconciliation_order_events(&order, report, Some(instrument), ts_now);
        let external = generate_external_order_status_events(
            &order,
            report,
            &report.account_id,
            instrument,
            ts_now,
        );

        for events in [&cached, &external] {
            let rejected = events.iter().find_map(|event| match event {
                OrderEventAny::Rejected(rejected) => Some(*rejected),
                _ => None,
            });

            let rejected = rejected.expect("reconciliation did not emit OrderRejected");
            assert_eq!(rejected.reason.as_str(), reason);
            assert_eq!(rejected.due_post_only, due_post_only);
            assert!(rejected.reconciliation);
        }
    }

    #[rstest]
    #[case(BarAggregation::Minute, 1, BybitKlineInterval::Minute1)]
    #[case(BarAggregation::Minute, 3, BybitKlineInterval::Minute3)]
    #[case(BarAggregation::Minute, 5, BybitKlineInterval::Minute5)]
    #[case(BarAggregation::Minute, 15, BybitKlineInterval::Minute15)]
    #[case(BarAggregation::Minute, 30, BybitKlineInterval::Minute30)]
    fn test_bar_spec_to_bybit_interval_minutes(
        #[case] aggregation: BarAggregation,
        #[case] step: u64,
        #[case] expected: BybitKlineInterval,
    ) {
        let result = bar_spec_to_bybit_interval(aggregation, step).unwrap();
        assert_eq!(result, expected);
    }

    #[rstest]
    #[case(BarAggregation::Hour, 1, BybitKlineInterval::Hour1)]
    #[case(BarAggregation::Hour, 2, BybitKlineInterval::Hour2)]
    #[case(BarAggregation::Hour, 4, BybitKlineInterval::Hour4)]
    #[case(BarAggregation::Hour, 6, BybitKlineInterval::Hour6)]
    #[case(BarAggregation::Hour, 12, BybitKlineInterval::Hour12)]
    fn test_bar_spec_to_bybit_interval_hours(
        #[case] aggregation: BarAggregation,
        #[case] step: u64,
        #[case] expected: BybitKlineInterval,
    ) {
        let result = bar_spec_to_bybit_interval(aggregation, step).unwrap();
        assert_eq!(result, expected);
    }

    #[rstest]
    #[case(BarAggregation::Day, 1, BybitKlineInterval::Day1)]
    #[case(BarAggregation::Week, 1, BybitKlineInterval::Week1)]
    #[case(BarAggregation::Month, 1, BybitKlineInterval::Month1)]
    fn test_bar_spec_to_bybit_interval_day_week_month(
        #[case] aggregation: BarAggregation,
        #[case] step: u64,
        #[case] expected: BybitKlineInterval,
    ) {
        let result = bar_spec_to_bybit_interval(aggregation, step).unwrap();
        assert_eq!(result, expected);
    }

    #[rstest]
    #[case(BarAggregation::Minute, 2)]
    #[case(BarAggregation::Minute, 10)]
    #[case(BarAggregation::Hour, 3)]
    #[case(BarAggregation::Hour, 24)]
    #[case(BarAggregation::Day, 2)]
    #[case(BarAggregation::Week, 2)]
    #[case(BarAggregation::Month, 2)]
    fn test_bar_spec_to_bybit_interval_unsupported_steps(
        #[case] aggregation: BarAggregation,
        #[case] step: u64,
    ) {
        let result = bar_spec_to_bybit_interval(aggregation, step);
        result.unwrap_err();
    }

    #[rstest]
    fn test_bar_spec_to_bybit_interval_unsupported_aggregation() {
        let result = bar_spec_to_bybit_interval(BarAggregation::Second, 1);
        result.unwrap_err();
    }

    #[rstest]
    #[case("1", 1, BarAggregation::Minute)]
    #[case("3", 3, BarAggregation::Minute)]
    #[case("5", 5, BarAggregation::Minute)]
    #[case("15", 15, BarAggregation::Minute)]
    #[case("30", 30, BarAggregation::Minute)]
    fn test_bybit_interval_to_bar_spec_minutes(
        #[case] interval: &str,
        #[case] expected_step: usize,
        #[case] expected_aggregation: BarAggregation,
    ) {
        let result = bybit_interval_to_bar_spec(interval).unwrap();
        assert_eq!(result, (expected_step, expected_aggregation));
    }

    #[rstest]
    #[case("60", 1, BarAggregation::Hour)]
    #[case("120", 2, BarAggregation::Hour)]
    #[case("240", 4, BarAggregation::Hour)]
    #[case("360", 6, BarAggregation::Hour)]
    #[case("720", 12, BarAggregation::Hour)]
    fn test_bybit_interval_to_bar_spec_hours(
        #[case] interval: &str,
        #[case] expected_step: usize,
        #[case] expected_aggregation: BarAggregation,
    ) {
        let result = bybit_interval_to_bar_spec(interval).unwrap();
        assert_eq!(result, (expected_step, expected_aggregation));
    }

    #[rstest]
    #[case("D", 1, BarAggregation::Day)]
    #[case("W", 1, BarAggregation::Week)]
    #[case("M", 1, BarAggregation::Month)]
    fn test_bybit_interval_to_bar_spec_day_week_month(
        #[case] interval: &str,
        #[case] expected_step: usize,
        #[case] expected_aggregation: BarAggregation,
    ) {
        let result = bybit_interval_to_bar_spec(interval).unwrap();
        assert_eq!(result, (expected_step, expected_aggregation));
    }

    #[rstest]
    #[case("2")]
    #[case("10")]
    #[case("100")]
    #[case("invalid")]
    #[case("")]
    fn test_bybit_interval_to_bar_spec_unsupported(#[case] interval: &str) {
        let result = bybit_interval_to_bar_spec(interval);
        assert!(result.is_none());
    }

    fn params_from(pairs: &[(&str, serde_json::Value)]) -> Params {
        Params::new(
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect(),
        )
    }

    #[rstest]
    fn test_parse_tp_sl_params_none_returns_defaults() {
        let result = parse_bybit_tp_sl_params(None).unwrap();
        assert!(!result.is_leverage);
        assert!(!result.has_tp_sl());
        assert!(!result.has_bbo());
        assert!(result.order_iv.is_none());
        assert!(result.mmp.is_none());
    }

    #[rstest]
    fn test_parse_tp_sl_params_empty_returns_defaults() {
        let p = Params::empty();
        let result = parse_bybit_tp_sl_params(Some(&p)).unwrap();
        assert!(!result.is_leverage);
        assert!(!result.has_tp_sl());
        assert!(!result.has_bbo());
        assert!(result.order_iv.is_none());
        assert!(result.mmp.is_none());
    }

    #[rstest]
    fn test_parse_tp_sl_params_valid_full() {
        let p = params_from(&[
            ("take_profit", json!("55000.00")),
            ("stop_loss", json!("47000.00")),
            ("tp_trigger_by", json!("MarkPrice")),
            ("sl_trigger_by", json!("IndexPrice")),
            ("tp_order_type", json!("Limit")),
            ("tp_limit_price", json!("54990.00")),
            ("sl_order_type", json!("Market")),
            ("close_on_trigger", json!(true)),
            ("is_leverage", json!(true)),
        ]);
        let result = parse_bybit_tp_sl_params(Some(&p)).unwrap();

        assert!(result.has_tp_sl());
        assert!(result.take_profit.is_some());
        assert!(result.stop_loss.is_some());
        assert_eq!(result.tp_trigger_by, Some(BybitTriggerType::MarkPrice));
        assert_eq!(result.sl_trigger_by, Some(BybitTriggerType::IndexPrice));
        assert_eq!(result.tp_order_type, Some(BybitOrderType::Limit));
        assert_eq!(result.sl_order_type, Some(BybitOrderType::Market));
        assert_eq!(result.tp_limit_price.as_deref(), Some("54990.00"));
        assert_eq!(result.close_on_trigger, Some(true));
        assert!(result.is_leverage);
    }

    #[rstest]
    fn test_parse_tp_sl_params_preserves_scientific_prices() {
        let p = params_from(&[
            ("take_profit", json!("55000")),
            ("stop_loss", json!("47000")),
            ("tp_order_type", json!("Limit")),
            ("sl_order_type", json!("Limit")),
            ("tp_limit_price", json!("5.499e4")),
            ("sl_limit_price", json!("4.699e4")),
            ("tp_trigger_price", json!("5.5e4")),
            ("sl_trigger_price", json!("4.7e4")),
        ]);
        let result = parse_bybit_tp_sl_params(Some(&p)).unwrap();

        assert_eq!(result.tp_limit_price.as_deref(), Some("5.499e4"));
        assert_eq!(result.sl_limit_price.as_deref(), Some("4.699e4"));
        assert_eq!(result.tp_trigger_price.as_deref(), Some("5.5e4"));
        assert_eq!(result.sl_trigger_price.as_deref(), Some("4.7e4"));
    }

    #[rstest]
    fn test_parse_tp_sl_params_preserves_tpsl_mode() {
        let p = params_from(&[
            ("take_profit", json!("55000.00")),
            ("tpsl_mode", json!("Partial")),
        ]);
        let result = parse_bybit_tp_sl_params(Some(&p)).unwrap();

        assert_eq!(result.tpsl_mode, Some(BybitTpSlMode::Partial));
    }

    #[rstest]
    #[case("Unknown")]
    #[case("partial")]
    #[case("garbage")]
    fn test_parse_tp_sl_params_rejects_invalid_tpsl_mode(#[case] mode: &str) {
        let p = params_from(&[("tpsl_mode", json!(mode))]);
        let err = parse_bybit_tp_sl_params(Some(&p)).unwrap_err();

        assert!(err.to_string().contains("invalid Bybit TP/SL mode"));
    }

    #[rstest]
    #[case("None", BybitOrderSmpType::None)]
    #[case("CancelMaker", BybitOrderSmpType::CancelMaker)]
    #[case("canceltaker", BybitOrderSmpType::CancelTaker)]
    #[case("CANCELBOTH", BybitOrderSmpType::CancelBoth)]
    fn test_parse_tp_sl_params_valid_smp_type(
        #[case] value: &str,
        #[case] expected: BybitOrderSmpType,
    ) {
        let p = params_from(&[("smp_type", json!(value))]);
        let result = parse_bybit_tp_sl_params(Some(&p)).unwrap();

        assert_eq!(result.smp_type, Some(expected));
    }

    #[rstest]
    fn test_parse_tp_sl_params_smp_type_absent_stays_none() {
        let p = params_from(&[("mmp", json!(true))]);
        let result = parse_bybit_tp_sl_params(Some(&p)).unwrap();

        assert_eq!(result.smp_type, None);
    }

    #[rstest]
    #[case(json!("Other"), "invalid Bybit smp_type: 'Other'")]
    #[case(json!("cancel_maker"), "invalid Bybit smp_type: 'cancel_maker'")]
    #[case(json!(""), "invalid Bybit smp_type: ''")]
    #[case(json!(1), "invalid type for 'smp_type'")]
    #[case(json!(true), "invalid type for 'smp_type'")]
    fn test_parse_tp_sl_params_rejects_invalid_smp_type(
        #[case] value: serde_json::Value,
        #[case] expected: &str,
    ) {
        let p = params_from(&[("smp_type", value)]);
        let err = parse_bybit_tp_sl_params(Some(&p)).unwrap_err();

        assert!(
            err.to_string().contains(expected),
            "expected '{expected}', was '{err}'"
        );
    }

    #[rstest]
    fn test_parse_tp_sl_params_valid_bbo() {
        let p = params_from(&[("bbo_side_type", json!("queue")), ("bbo_level", json!(3))]);
        let result = parse_bybit_tp_sl_params(Some(&p)).unwrap();

        assert!(result.has_bbo());
        assert_eq!(result.bbo_side_type, Some(BybitBboSideType::Queue));
        assert_eq!(result.bbo_level.as_deref(), Some("3"));
    }

    #[rstest]
    fn test_parse_tp_sl_params_rejects_invalid_bbo() {
        let cases = vec![
            (
                params_from(&[("bbo_side_type", json!("Queue"))]),
                "must be provided together",
            ),
            (
                params_from(&[("bbo_level", json!("1"))]),
                "must be provided together",
            ),
            (
                params_from(&[
                    ("bbo_side_type", json!("invalid")),
                    ("bbo_level", json!("1")),
                ]),
                "invalid Bybit bbo_side_type",
            ),
            (
                params_from(&[("bbo_side_type", json!("Queue")), ("bbo_level", json!("6"))]),
                "invalid 'bbo_level'",
            ),
            (
                params_from(&[("bbo_side_type", json!(1)), ("bbo_level", json!("1"))]),
                "invalid type for 'bbo_side_type'",
            ),
            (
                params_from(&[
                    ("bbo_side_type", json!("Queue")),
                    ("bbo_level", json!(true)),
                ]),
                "invalid type for 'bbo_level'",
            ),
        ];

        for (p, expected) in cases {
            let err = parse_bybit_tp_sl_params(Some(&p)).unwrap_err();
            assert!(err.to_string().contains(expected));
        }
    }

    #[rstest]
    #[case("abc")]
    #[case("nan")]
    #[case("inf")]
    #[case("-1.0")]
    fn test_parse_tp_sl_params_rejects_invalid_take_profit(#[case] price: &str) {
        let p = params_from(&[("take_profit", json!(price))]);
        parse_bybit_tp_sl_params(Some(&p)).unwrap_err();
    }

    #[rstest]
    #[case("abc")]
    #[case("nan")]
    #[case("inf")]
    fn test_parse_tp_sl_params_rejects_invalid_stop_loss(#[case] price: &str) {
        let p = params_from(&[("stop_loss", json!(price))]);
        parse_bybit_tp_sl_params(Some(&p)).unwrap_err();
    }

    #[rstest]
    #[case("nan")]
    #[case("inf")]
    #[case("-5.0")]
    #[case("-1e-400")]
    #[case("-0.00000000000000000000000000001")]
    #[case("-0.00000000000000000000000000001e1")]
    #[case("55_000")]
    #[case("not_a_number")]
    fn test_parse_tp_sl_params_rejects_invalid_limit_price(#[case] price: &str) {
        let p = params_from(&[
            ("take_profit", json!("55000.00")),
            ("tp_order_type", json!("Limit")),
            ("tp_limit_price", json!(price)),
        ]);
        parse_bybit_tp_sl_params(Some(&p)).unwrap_err();
    }

    #[rstest]
    fn test_parse_tp_sl_params_rejects_invalid_trigger_type() {
        let p = params_from(&[
            ("take_profit", json!("55000.00")),
            ("tp_trigger_by", json!("InvalidType")),
        ]);
        parse_bybit_tp_sl_params(Some(&p)).unwrap_err();
    }

    #[rstest]
    fn test_parse_tp_sl_params_rejects_invalid_order_type() {
        let p = params_from(&[
            ("stop_loss", json!("47000.00")),
            ("sl_order_type", json!("Stop")),
        ]);
        parse_bybit_tp_sl_params(Some(&p)).unwrap_err();
    }

    #[rstest]
    fn test_parse_tp_sl_params_rejects_limit_without_limit_price() {
        let p = params_from(&[
            ("take_profit", json!("55000.00")),
            ("tp_order_type", json!("Limit")),
        ]);
        let err = parse_bybit_tp_sl_params(Some(&p)).unwrap_err();
        assert!(err.to_string().contains("tp_limit_price"));
    }

    #[rstest]
    fn test_parse_tp_sl_params_rejects_limit_price_without_limit_type() {
        let p = params_from(&[
            ("take_profit", json!("55000.00")),
            ("tp_limit_price", json!("54990.00")),
        ]);
        let err = parse_bybit_tp_sl_params(Some(&p)).unwrap_err();
        assert!(err.to_string().contains("tp_order_type"));
    }

    #[rstest]
    fn test_parse_tp_sl_params_rejects_orphaned_tp_fields() {
        let p = params_from(&[("tp_trigger_by", json!("MarkPrice"))]);
        let err = parse_bybit_tp_sl_params(Some(&p)).unwrap_err();
        assert!(err.to_string().contains("TP override fields require"));
    }

    #[rstest]
    fn test_parse_tp_sl_params_accepts_numeric_prices() {
        let p = params_from(&[("take_profit", json!(55000.0)), ("stop_loss", json!(47000))]);
        let result = parse_bybit_tp_sl_params(Some(&p)).unwrap();
        assert!(result.take_profit.is_some());
        assert!(result.stop_loss.is_some());
    }

    #[rstest]
    fn test_parse_tp_sl_params_rejects_orphaned_sl_fields() {
        let p = params_from(&[("sl_trigger_by", json!("IndexPrice"))]);
        let err = parse_bybit_tp_sl_params(Some(&p)).unwrap_err();
        assert!(err.to_string().contains("SL override fields require"));
    }

    #[rstest]
    fn test_parse_tp_sl_params_rejects_bool_order_iv() {
        let p = params_from(&[("order_iv", json!(true))]);
        let err = parse_bybit_tp_sl_params(Some(&p)).unwrap_err();
        assert!(err.to_string().contains("order_iv"));
    }

    #[rstest]
    fn test_parse_tp_sl_params_rejects_string_mmp() {
        let p = params_from(&[("mmp", json!("true"))]);
        let err = parse_bybit_tp_sl_params(Some(&p)).unwrap_err();
        assert!(err.to_string().contains("mmp"));
    }

    #[rstest]
    fn test_parse_tp_sl_params_order_iv_string() {
        let p = params_from(&[("order_iv", json!("0.75"))]);
        let result = parse_bybit_tp_sl_params(Some(&p)).unwrap();
        assert_eq!(result.order_iv.as_deref(), Some("0.75"));
    }

    #[rstest]
    fn test_parse_tp_sl_params_order_iv_numeric() {
        let p = params_from(&[("order_iv", json!(0.75))]);
        let result = parse_bybit_tp_sl_params(Some(&p)).unwrap();
        assert_eq!(result.order_iv.as_deref(), Some("0.75"));
    }

    #[rstest]
    fn test_parse_tp_sl_params_mmp() {
        let p = params_from(&[("mmp", json!(true))]);
        let result = parse_bybit_tp_sl_params(Some(&p)).unwrap();
        assert_eq!(result.mmp, Some(true));
    }

    #[rstest]
    #[case(0, BybitPositionIdx::OneWay)]
    #[case(1, BybitPositionIdx::BuyHedge)]
    #[case(2, BybitPositionIdx::SellHedge)]
    fn test_parse_tp_sl_params_position_idx_valid(
        #[case] idx: i64,
        #[case] expected: BybitPositionIdx,
    ) {
        let p = params_from(&[("position_idx", json!(idx))]);
        let result = parse_bybit_tp_sl_params(Some(&p)).unwrap();
        assert_eq!(result.position_idx, Some(expected));
    }

    #[rstest]
    #[case(json!(3))]
    #[case(json!(-1))]
    #[case(json!("1"))]
    #[case(json!(true))]
    fn test_parse_tp_sl_params_position_idx_invalid(#[case] value: serde_json::Value) {
        let p = params_from(&[("position_idx", value)]);
        let err = parse_bybit_tp_sl_params(Some(&p)).unwrap_err();
        assert!(err.to_string().contains("position_idx"));
    }

    #[rstest]
    #[case(
        BybitOrderType::Market,
        BybitStopOrderType::TakeProfit,
        BybitTriggerDirection::RisesTo,
        BybitOrderSide::Sell,
        OrderType::MarketIfTouched
    )]
    #[case(
        BybitOrderType::Market,
        BybitStopOrderType::StopLoss,
        BybitTriggerDirection::FallsTo,
        BybitOrderSide::Sell,
        OrderType::StopMarket
    )]
    #[case(
        BybitOrderType::Market,
        BybitStopOrderType::TakeProfit,
        BybitTriggerDirection::FallsTo,
        BybitOrderSide::Buy,
        OrderType::MarketIfTouched
    )]
    #[case(
        BybitOrderType::Market,
        BybitStopOrderType::StopLoss,
        BybitTriggerDirection::RisesTo,
        BybitOrderSide::Buy,
        OrderType::StopMarket
    )]
    #[case(
        BybitOrderType::Limit,
        BybitStopOrderType::TakeProfit,
        BybitTriggerDirection::RisesTo,
        BybitOrderSide::Sell,
        OrderType::LimitIfTouched
    )]
    #[case(
        BybitOrderType::Limit,
        BybitStopOrderType::StopLoss,
        BybitTriggerDirection::FallsTo,
        BybitOrderSide::Sell,
        OrderType::StopLimit
    )]
    #[case(
        BybitOrderType::Limit,
        BybitStopOrderType::PartialTakeProfit,
        BybitTriggerDirection::FallsTo,
        BybitOrderSide::Buy,
        OrderType::LimitIfTouched
    )]
    #[case(
        BybitOrderType::Limit,
        BybitStopOrderType::PartialStopLoss,
        BybitTriggerDirection::RisesTo,
        BybitOrderSide::Buy,
        OrderType::StopLimit
    )]
    #[case(
        BybitOrderType::Market,
        BybitStopOrderType::TpslOrder,
        BybitTriggerDirection::FallsTo,
        BybitOrderSide::Sell,
        OrderType::StopMarket
    )]
    #[case(
        BybitOrderType::Market,
        BybitStopOrderType::Stop,
        BybitTriggerDirection::RisesTo,
        BybitOrderSide::Buy,
        OrderType::StopMarket
    )]
    #[case(
        BybitOrderType::Market,
        BybitStopOrderType::Stop,
        BybitTriggerDirection::FallsTo,
        BybitOrderSide::Sell,
        OrderType::StopMarket
    )]
    #[case(
        BybitOrderType::Market,
        BybitStopOrderType::TrailingStop,
        BybitTriggerDirection::FallsTo,
        BybitOrderSide::Sell,
        OrderType::StopMarket
    )]
    #[case(
        BybitOrderType::Limit,
        BybitStopOrderType::TrailingStop,
        BybitTriggerDirection::RisesTo,
        BybitOrderSide::Buy,
        OrderType::StopLimit
    )]
    fn test_parse_bybit_order_type_conditional(
        #[case] order_type: BybitOrderType,
        #[case] stop_order_type: BybitStopOrderType,
        #[case] trigger_direction: BybitTriggerDirection,
        #[case] side: BybitOrderSide,
        #[case] expected: OrderType,
    ) {
        let result = parse_bybit_order_type(order_type, stop_order_type, trigger_direction, side);
        assert_eq!(result, expected);
    }

    #[rstest]
    #[case(
        BybitOrderType::Market,
        BybitStopOrderType::None,
        BybitTriggerDirection::None,
        BybitOrderSide::Buy,
        OrderType::Market
    )]
    #[case(
        BybitOrderType::Limit,
        BybitStopOrderType::Unknown,
        BybitTriggerDirection::None,
        BybitOrderSide::Sell,
        OrderType::Limit
    )]
    #[case(
        BybitOrderType::Market,
        BybitStopOrderType::TakeProfit,
        BybitTriggerDirection::None,
        BybitOrderSide::Sell,
        OrderType::Market
    )]
    #[case(
        BybitOrderType::Limit,
        BybitStopOrderType::StopLoss,
        BybitTriggerDirection::None,
        BybitOrderSide::Buy,
        OrderType::Limit
    )]
    fn test_parse_bybit_order_type_plain(
        #[case] order_type: BybitOrderType,
        #[case] stop_order_type: BybitStopOrderType,
        #[case] trigger_direction: BybitTriggerDirection,
        #[case] side: BybitOrderSide,
        #[case] expected: OrderType,
    ) {
        let result = parse_bybit_order_type(order_type, stop_order_type, trigger_direction, side);
        assert_eq!(result, expected);
    }

    #[rstest]
    fn test_parse_order_status_report_take_profit() {
        let instrument = linear_instrument();
        let json = load_test_json("http_get_orders_realtime_tp_sl.json");
        let response: BybitOpenOrdersResponse = serde_json::from_str(&json).unwrap();
        let order = &response.result.list[0];
        let account_id = AccountId::new("BYBIT-001");

        let report = parse_order_status_report(order, &instrument, account_id, TS).unwrap();

        assert_eq!(report.order_type, OrderType::MarketIfTouched);
        assert_eq!(report.order_side, OrderSide::Sell.into());
        assert_eq!(report.order_status, OrderStatus::Accepted);
        assert!(report.trigger_price.is_some());
        assert_eq!(
            report.trigger_price.unwrap(),
            Price::from_str("55000.0").unwrap()
        );
        assert_eq!(report.trigger_type, Some(TriggerType::LastPrice));
        assert!(report.reduce_only);
    }

    #[rstest]
    fn test_parse_order_status_report_stop_loss_limit() {
        let instrument = linear_instrument();
        let json = load_test_json("http_get_orders_realtime_tp_sl.json");
        let response: BybitOpenOrdersResponse = serde_json::from_str(&json).unwrap();
        let order = &response.result.list[1];
        let account_id = AccountId::new("BYBIT-001");

        let report = parse_order_status_report(order, &instrument, account_id, TS).unwrap();

        assert_eq!(report.order_type, OrderType::StopLimit);
        assert_eq!(report.order_side, OrderSide::Sell.into());
        assert_eq!(report.order_status, OrderStatus::Accepted);
        assert!(report.trigger_price.is_some());
        assert_eq!(
            report.trigger_price.unwrap(),
            Price::from_str("48000.0").unwrap()
        );
        assert!(report.price.is_some());
        assert_eq!(report.price.unwrap(), Price::from_str("47500.0").unwrap());
        assert_eq!(report.trigger_type, Some(TriggerType::LastPrice));
        assert!(report.reduce_only);
    }

    #[rstest]
    #[case::empty("", true)]
    #[case::zero("0", true)]
    #[case::padded_zero("0.0000", true)]
    #[case::zero_beyond_decimal_scale("0.0000000000000000000000000000000000000000", true)]
    #[case::smallest_spot_tick("0.0001", false)]
    #[case::nonzero_beyond_decimal_scale("0.0000000000000000000000000000000000000001", false)]
    #[case::invalid("0.0.0", false)]
    fn test_is_price_unset(#[case] value: &str, #[case] expected: bool) {
        assert_eq!(is_price_unset(value), expected);
    }

    #[rstest]
    #[case::empty("")]
    #[case::padded_zero("0.0000")]
    fn test_parse_order_status_report_unset_prices(#[case] unset: &str) {
        let instrument = linear_instrument();
        let json = load_test_json("http_get_orders_realtime.json");
        let mut response: BybitOpenOrdersResponse = serde_json::from_str(&json).unwrap();
        let order = &mut response.result.list[0];
        order.price = unset.to_string();
        order.avg_price = Some(unset.to_string());
        order.trigger_price = unset.to_string();
        let account_id = AccountId::new("BYBIT-001");

        let report = parse_order_status_report(order, &instrument, account_id, TS).unwrap();

        assert_eq!(report.price, None);
        assert_eq!(report.avg_px, None);
        assert_eq!(report.trigger_price, None);
        assert_eq!(report.trigger_type, None);
    }

    #[rstest]
    fn test_parse_order_status_report_preserves_nonzero_prices() {
        let instrument = linear_instrument();
        let json = load_test_json("http_get_orders_realtime_tp_sl.json");
        let mut response: BybitOpenOrdersResponse = serde_json::from_str(&json).unwrap();
        let order = &mut response.result.list[1];
        order.price = "0.3".to_string();
        order.avg_price = Some("0.0001".to_string());
        order.trigger_price = "0.2".to_string();
        let account_id = AccountId::new("BYBIT-001");

        let report = parse_order_status_report(order, &instrument, account_id, TS).unwrap();

        assert_eq!(report.price.unwrap().as_decimal(), dec!(0.3));
        assert_eq!(report.avg_px, Some(dec!(0.0001)));
        assert_eq!(report.trigger_price.unwrap().as_decimal(), dec!(0.2));
        assert_eq!(report.trigger_type, Some(TriggerType::LastPrice));
    }

    #[rstest]
    #[case::price("0.0.0", "0", "0", "order.price")]
    #[case::avg_price("0", "0.0.0", "0", "avg_price")]
    #[case::trigger_price("0", "0", "0.0.0", "order.triggerPrice")]
    fn test_parse_order_status_report_rejects_invalid_price(
        #[case] price: &str,
        #[case] avg_price: &str,
        #[case] trigger_price: &str,
        #[case] field: &str,
    ) {
        let instrument = linear_instrument();
        let json = load_test_json("http_get_orders_realtime.json");
        let mut response: BybitOpenOrdersResponse = serde_json::from_str(&json).unwrap();
        let order = &mut response.result.list[0];
        order.price = price.to_string();
        order.avg_price = Some(avg_price.to_string());
        order.trigger_price = trigger_price.to_string();
        let account_id = AccountId::new("BYBIT-001");

        let error = parse_order_status_report(order, &instrument, account_id, TS).unwrap_err();

        assert!(
            error
                .to_string()
                .starts_with(&format!("Failed to parse {field}='0.0.0'")),
            "{error}"
        );
    }

    #[rstest]
    #[case::oneway(0, "BTCUSDT-LINEAR.BYBIT-ONEWAY")]
    #[case::long(1, "BTCUSDT-LINEAR.BYBIT-LONG")]
    #[case::short(2, "BTCUSDT-LINEAR.BYBIT-SHORT")]
    #[case::unknown(99, "BTCUSDT-LINEAR.BYBIT-UNKNOWN")]
    fn test_make_venue_position_id(#[case] position_idx: i32, #[case] expected: &str) {
        let instrument_id = InstrumentId::from("BTCUSDT-LINEAR.BYBIT");
        let result = make_venue_position_id(instrument_id, position_idx);
        assert_eq!(result, PositionId::from(expected));
    }

    #[rstest]
    #[case::oneway(0, None)]
    #[case::long(1, Some("BTCUSDT-LINEAR.BYBIT-LONG"))]
    #[case::short(2, Some("BTCUSDT-LINEAR.BYBIT-SHORT"))]
    #[case::unknown(99, None)]
    fn test_make_hedge_venue_position_id(
        #[case] position_idx: i32,
        #[case] expected: Option<&str>,
    ) {
        let instrument_id = InstrumentId::from("BTCUSDT-LINEAR.BYBIT");
        let result = make_hedge_venue_position_id(instrument_id, position_idx);
        assert_eq!(result, expected.map(PositionId::from));
    }

    #[rstest]
    #[case::buy_open(BybitOrderSide::Buy, false, BybitPositionIdx::BuyHedge)]
    #[case::sell_open(BybitOrderSide::Sell, false, BybitPositionIdx::SellHedge)]
    #[case::sell_close_long(BybitOrderSide::Sell, true, BybitPositionIdx::BuyHedge)]
    #[case::buy_close_short(BybitOrderSide::Buy, true, BybitPositionIdx::SellHedge)]
    fn test_resolve_position_idx_hedge_mode(
        #[case] side: BybitOrderSide,
        #[case] is_reduce_only: bool,
        #[case] expected: BybitPositionIdx,
    ) {
        let idx = resolve_position_idx(
            Some(BybitPositionMode::BothSides),
            side,
            is_reduce_only,
            None,
        );
        assert_eq!(idx, Some(expected));
    }

    #[rstest]
    fn test_resolve_position_idx_one_way_mode() {
        let idx = resolve_position_idx(
            Some(BybitPositionMode::MergedSingle),
            BybitOrderSide::Buy,
            false,
            None,
        );
        assert_eq!(idx, Some(BybitPositionIdx::OneWay));
    }

    #[rstest]
    fn test_resolve_position_idx_manual_override_wins() {
        let idx = resolve_position_idx(
            Some(BybitPositionMode::BothSides),
            BybitOrderSide::Buy,
            false,
            Some(BybitPositionIdx::SellHedge),
        );
        assert_eq!(idx, Some(BybitPositionIdx::SellHedge));
    }

    #[rstest]
    fn test_resolve_position_idx_returns_none_when_unconfigured() {
        let idx = resolve_position_idx(None, BybitOrderSide::Buy, false, None);
        assert!(idx.is_none());
    }

    #[rstest]
    fn test_parse_fill_report_venue_position_id_is_none() {
        let instrument = linear_instrument();
        let json = load_test_json("http_get_executions.json");
        let response: BybitTradeHistoryResponse = serde_json::from_str(&json).unwrap();
        let execution = &response.result.list[0];
        let account_id = AccountId::new("BYBIT-001");

        let report = parse_fill_report(execution, account_id, &instrument, TS).unwrap();

        assert_eq!(report.venue_position_id, None);
    }

    #[rstest]
    #[case::corporate_action("CorporateAction", BybitExecType::CorporateAction, true)]
    #[case::forward_split_settle("ForwardSplitSettle", BybitExecType::ForwardSplitSettle, true)]
    #[case::reverse_split_settle("ReverseSplitSettle", BybitExecType::ReverseSplitSettle, true)]
    #[case::dividend("Dividend", BybitExecType::Dividend, true)]
    #[case::unknown_literal("UNKNOWN", BybitExecType::Unknown, false)]
    #[case::unrecognized("StockMerger", BybitExecType::Unknown, false)]
    fn test_parse_http_exec_type_fill_report(
        #[case] exec_type: &str,
        #[case] expected: BybitExecType,
        #[case] exchange_generated: bool,
    ) {
        let instrument = linear_instrument();
        let json = load_test_json("http_get_executions.json");
        let mut value: serde_json::Value = serde_json::from_str(&json).unwrap();
        value["result"]["list"][0]["execType"] = json!(exec_type);
        let response: BybitTradeHistoryResponse = serde_json::from_value(value).unwrap();
        let execution = &response.result.list[0];
        let account_id = AccountId::new("BYBIT-001");

        assert_eq!(execution.exec_type, expected);
        assert_eq!(
            execution.exec_type.is_exchange_generated(),
            exchange_generated
        );

        let report = parse_fill_report(execution, account_id, &instrument, TS).unwrap();

        assert_eq!(
            report.venue_order_id,
            VenueOrderId::from("8c065341-7b52-4ca9-ac2c-37e31ac55c94")
        );
    }

    #[rstest]
    fn test_parse_order_status_report_venue_position_id_for_hedge() {
        let instrument = linear_instrument();
        let json = load_test_json("http_get_orders_realtime_tp_sl.json");
        let response: BybitOpenOrdersResponse = serde_json::from_str(&json).unwrap();
        let mut order = response.result.list[0].clone();
        order.position_idx = 2;
        let account_id = AccountId::new("BYBIT-001");

        let report = parse_order_status_report(&order, &instrument, account_id, TS).unwrap();

        assert_eq!(
            report.venue_position_id,
            Some(PositionId::from("BTCUSDT-LINEAR.BYBIT-SHORT"))
        );
    }

    #[rstest]
    fn test_parse_position_status_report_venue_position_id_for_hedge() {
        let json = load_test_json("http_get_positions.json");
        let response: BybitPositionListResponse = serde_json::from_str(&json).unwrap();
        let mut position = response.result.list[0].clone();
        position.position_idx = BybitPositionIdx::BuyHedge;
        let instrument = linear_instrument();
        let account_id = AccountId::new("BYBIT-001");

        let report = parse_position_status_report(&position, account_id, &instrument, TS).unwrap();

        assert_eq!(
            report.venue_position_id,
            Some(PositionId::from("BTCUSDT-LINEAR.BYBIT-LONG"))
        );
    }

    #[rstest]
    fn test_parse_order_status_report_venue_position_id_is_none() {
        let instrument = linear_instrument();
        let json = load_test_json("http_get_orders_realtime_tp_sl.json");
        let response: BybitOpenOrdersResponse = serde_json::from_str(&json).unwrap();
        let order = &response.result.list[0]; // TP order, positionIdx=0
        let account_id = AccountId::new("BYBIT-001");

        let report = parse_order_status_report(order, &instrument, account_id, TS).unwrap();

        assert_eq!(report.venue_position_id, None);
    }
}
