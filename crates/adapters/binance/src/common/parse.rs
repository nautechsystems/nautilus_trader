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

//! Parsing utilities for Binance API responses.
//!
//! Provides conversion functions to transform raw Binance exchange data
//! into Nautilus domain objects such as instruments and market data.

use std::str::FromStr;

use anyhow::Context;
use nautilus_core::{
    Params, correctness::check_valid_string_utf8, nanos::UnixNanos, serialization::decimal,
};
use nautilus_model::{
    data::{
        Bar, BarSpecification, BarType, BookOrder, OrderBookDelta, OrderBookDeltas, QuoteTick,
        TradeTick,
    },
    enums::{
        AggressorSide, AssetClass, BarAggregation, BookAction, LiquiditySide, OrderSide,
        OrderStatus, OrderType, PriceType, RecordFlag, TimeInForce, TriggerType,
    },
    identifiers::{AccountId, InstrumentId, OrderListId, Symbol, TradeId, Venue, VenueOrderId},
    instruments::{
        Instrument, any::InstrumentAny, crypto_future::CryptoFuture,
        crypto_perpetual::CryptoPerpetual, currency_pair::CurrencyPair,
        perpetual_contract::PerpetualContract,
    },
    reports::{FillReport, OrderStatusReport},
    types::{AccountBalance, Currency, Money, Price, Quantity},
};
use rust_decimal::Decimal;
use serde_json::Value;

use super::{bar::BinanceBar, instruments::CONTRACT_TYPE_INFO_KEY};
use crate::{
    common::{
        consts::BINANCE,
        encoder::decode_client_order_id,
        enums::{
            BinanceContractStatus, BinanceKlineInterval, BinanceProductType, BinanceTradingStatus,
        },
        symbol::format_instrument_id,
    },
    futures::http::models::{BinanceFuturesCoinSymbol, BinanceFuturesUsdSymbol},
    spot::{
        http::models::{
            BinanceAccountTrade, BinanceKlines, BinanceLotSizeFilterSbe, BinanceNewOrderResponse,
            BinanceNotionalFilter, BinanceOrderResponse, BinancePriceFilterSbe, BinanceSymbolJson,
            BinanceSymbolSbe, BinanceTrades,
        },
        sbe::spot::{
            order_side::OrderSide as SbeOrderSide, order_status::OrderStatus as SbeOrderStatus,
            order_type::OrderType as SbeOrderType, time_in_force::TimeInForce as SbeTimeInForce,
        },
    },
};
pub(crate) const CONTRACT_TYPE_PERPETUAL: &str = "PERPETUAL";
pub(crate) const CONTRACT_TYPE_TRADIFI_PERPETUAL: &str = "TRADIFI_PERPETUAL";
const CONTRACT_TYPE_CURRENT_WEEK: &str = "CURRENT_WEEK";
const CONTRACT_TYPE_NEXT_WEEK: &str = "NEXT_WEEK";
const CONTRACT_TYPE_CURRENT_MONTH: &str = "CURRENT_MONTH";
const CONTRACT_TYPE_NEXT_MONTH: &str = "NEXT_MONTH";
const CONTRACT_TYPE_CURRENT_QUARTER: &str = "CURRENT_QUARTER";
const CONTRACT_TYPE_NEXT_QUARTER: &str = "NEXT_QUARTER";

pub(crate) fn parse_millis(value: i64, field: &str) -> anyhow::Result<UnixNanos> {
    parse_timestamp(value, UnixNanos::from_millis_checked(value), field)
}

pub(crate) fn parse_micros(value: i64, field: &str) -> anyhow::Result<UnixNanos> {
    parse_timestamp(value, UnixNanos::from_micros_checked(value), field)
}

fn parse_timestamp(
    value: i64,
    timestamp: Option<UnixNanos>,
    field: &str,
) -> anyhow::Result<UnixNanos> {
    timestamp.ok_or_else(|| {
        if value < 0 {
            anyhow::anyhow!("invalid negative Binance {field} timestamp: {value}")
        } else {
            anyhow::anyhow!("Binance {field} timestamp is outside the UnixNanos range: {value}")
        }
    })
}

pub(crate) fn parse_millis_or_init(value: i64, field: &str, ts_init: UnixNanos) -> UnixNanos {
    timestamp_or_init(parse_millis(value, field), ts_init)
}

pub(crate) fn parse_micros_or_init(value: i64, field: &str, ts_init: UnixNanos) -> UnixNanos {
    timestamp_or_init(parse_micros(value, field), ts_init)
}

fn timestamp_or_init(timestamp: anyhow::Result<UnixNanos>, ts_init: UnixNanos) -> UnixNanos {
    match timestamp {
        Ok(timestamp) => timestamp,
        Err(e) => {
            log::warn!("{e}; using initialization timestamp");
            ts_init
        }
    }
}

fn parse_tradifi_asset_class(symbol: &BinanceFuturesUsdSymbol) -> anyhow::Result<AssetClass> {
    let underlying_type = symbol.underlying_type.as_deref().with_context(|| {
        format!(
            "Missing underlying type for TRADIFI_PERPETUAL symbol '{}'",
            symbol.symbol
        )
    })?;

    // Binance uses CN_EQUITY for some China-listed TradFi perpetuals,
    // including UNITREEUSDT. It has the same instrument semantics as the
    // other equity underlying types supported here.
    match underlying_type {
        "EQUITY" | "CN_EQUITY" | "KR_EQUITY" | "HK_EQUITY" | "PREMARKET" => Ok(AssetClass::Equity),
        "COMMODITY" => Ok(AssetClass::Commodity),
        "FX" => Ok(AssetClass::FX),
        _ => anyhow::bail!(
            "Unsupported underlying type '{underlying_type}' for TRADIFI_PERPETUAL symbol '{}'",
            symbol.symbol
        ),
    }
}

/// Returns a currency from the internal map or creates a new crypto currency.
pub fn get_currency(code: &str) -> Currency {
    Currency::get_or_create_crypto(code)
}

fn parse_instrument_currency(code: &str) -> anyhow::Result<Currency> {
    check_valid_string_utf8(code, "asset code")?;
    Ok(get_currency(code))
}

/// Extracts filter values from Binance symbol filters array.
fn get_filter<'a>(filters: &'a [Value], filter_type: &str) -> Option<&'a Value> {
    filters.iter().find(|f| {
        f.get("filterType")
            .and_then(|v| v.as_str())
            .is_some_and(|t| t == filter_type)
    })
}

/// Parses a string field from a JSON value.
fn parse_filter_string(filter: &Value, field: &str) -> anyhow::Result<String> {
    filter
        .get(field)
        .and_then(|v| v.as_str())
        .map(String::from)
        .ok_or_else(|| anyhow::anyhow!("Missing field '{field}' in filter"))
}

/// Parses a Price from a filter field.
fn parse_filter_price(filter: &Value, field: &str) -> anyhow::Result<Price> {
    let value = parse_filter_string(filter, field)?;
    Price::from_str(&value).map_err(|e| anyhow::anyhow!("Failed to parse {field}='{value}': {e}"))
}

/// Parses a Quantity from a filter field.
fn parse_filter_quantity(filter: &Value, field: &str) -> anyhow::Result<Quantity> {
    let value = parse_filter_string(filter, field)?;
    Quantity::from_str(&value)
        .map_err(|e| anyhow::anyhow!("Failed to parse {field}='{value}': {e}"))
}

/// Parses the futures `MIN_NOTIONAL` filter into a `Money` value in `currency`.
///
/// Leaves absent, empty, and non-positive values unset.
fn parse_futures_min_notional(
    filters: &[Value],
    currency: Currency,
) -> anyhow::Result<Option<Money>> {
    let Some(raw) = get_filter(filters, "MIN_NOTIONAL")
        .and_then(|filter| filter.get("notional"))
        .and_then(Value::as_str)
        .filter(|raw| !raw.trim().is_empty())
    else {
        return Ok(None);
    };

    let amount = decimal::parse(raw).context("Invalid Futures MIN_NOTIONAL")?;
    if amount <= Decimal::ZERO {
        return Ok(None);
    }

    Money::from_decimal(amount, currency)
        .map(Some)
        .context("Invalid Futures MIN_NOTIONAL")
}

/// Parses a venue quantity string into a `Quantity` at the given precision.
///
/// Returns `None` for unparsable, zero, or negative values. Goes through
/// `Decimal` so equality comparisons against domain quantities are exact and
/// independent of `f64` rounding.
#[must_use]
pub(crate) fn parse_quantity_at_precision(raw: &str, precision: u8) -> Option<Quantity> {
    let decimal = Decimal::from_str(raw).ok()?;
    if !decimal.is_sign_positive() || decimal.is_zero() {
        return None;
    }

    Quantity::from_decimal_dp(decimal, precision).ok()
}

/// Parses a venue price string into a `Price` at the given precision.
///
/// Returns `None` for unparsable, zero, or negative values. Goes through
/// `Decimal` for exact comparison semantics.
#[must_use]
pub(crate) fn parse_price_at_precision(raw: &str, precision: u8) -> Option<Price> {
    let decimal = Decimal::from_str(raw).ok()?;
    if !decimal.is_sign_positive() || decimal.is_zero() {
        return None;
    }

    Price::from_decimal_dp(decimal, precision).ok()
}

/// Parses a required venue decimal string.
pub(crate) fn parse_required_decimal(raw: &str, field: &str) -> anyhow::Result<Decimal> {
    Decimal::from_str(raw).map_err(|e| anyhow::anyhow!("invalid {field}='{raw}': {e}"))
}

/// Parses a required venue quantity string into a `Quantity` at the given precision.
pub(crate) fn parse_required_quantity_at_precision(
    raw: &str,
    precision: u8,
    field: &str,
) -> anyhow::Result<Quantity> {
    let decimal = parse_required_decimal(raw, field)?;
    Quantity::from_decimal_dp(decimal, precision)
        .map_err(|e| anyhow::anyhow!("invalid {field}='{raw}' at precision {precision}: {e}"))
}

/// Parses a required venue price string into a `Price` at the given precision.
pub(crate) fn parse_required_price_at_precision(
    raw: &str,
    precision: u8,
    field: &str,
) -> anyhow::Result<Price> {
    let decimal = parse_required_decimal(raw, field)?;
    Price::from_decimal_dp(decimal, precision)
        .map_err(|e| anyhow::anyhow!("invalid {field}='{raw}' at precision {precision}: {e}"))
}

/// Re-precisions an existing `Quantity` to the given precision via `Decimal`.
#[must_use]
pub(crate) fn quantity_at_precision(quantity: Quantity, precision: u8) -> Option<Quantity> {
    Quantity::from_decimal_dp(quantity.as_decimal(), precision).ok()
}

/// Re-precisions an existing `Price` to the given precision via `Decimal`.
#[must_use]
pub(crate) fn price_at_precision(price: Price, precision: u8) -> Option<Price> {
    Price::from_decimal_dp(price.as_decimal(), precision).ok()
}

/// Returns whether an instrument parse error reports a non-trading venue status.
///
/// Non-trading symbols are routine in full instrument loads, so callers demote
/// these skips to debug unless the symbol was explicitly selected.
#[must_use]
pub(crate) fn is_not_trading_error(error: &anyhow::Error) -> bool {
    error
        .chain()
        .any(|cause| cause.to_string().contains("is not trading"))
}

/// Returns whether an instrument parse failure should be logged as a warning.
///
/// Non-trading skips stay at debug during bulk loads; explicitly selected
/// symbols and unexpected parse failures honor `log_warnings`.
#[must_use]
pub(crate) fn should_warn_on_instrument_parse_error(
    log_warnings: bool,
    explicit: bool,
    error: &anyhow::Error,
) -> bool {
    if !explicit && is_not_trading_error(error) {
        return false;
    }
    log_warnings
}

/// Parses a USD-M Futures symbol definition into a Nautilus futures instrument.
///
/// # Errors
///
/// Returns an error if:
/// - Required filter values are missing (`PRICE_FILTER`, `LOT_SIZE`).
/// - Price or quantity values cannot be parsed.
/// - The contract type is not a supported perpetual or delivery contract.
/// - A `TRADIFI_PERPETUAL` underlying type is missing or unsupported.
pub fn parse_usdm_instrument(
    symbol: &BinanceFuturesUsdSymbol,
    ts_event: UnixNanos,
    ts_init: UnixNanos,
) -> anyhow::Result<InstrumentAny> {
    parse_usdm_instrument_with_fees(symbol, ts_event, ts_init)
}

pub(crate) fn parse_usdm_instrument_with_fees(
    symbol: &BinanceFuturesUsdSymbol,
    ts_event: UnixNanos,
    ts_init: UnixNanos,
) -> anyhow::Result<InstrumentAny> {
    enum ContractKind {
        CryptoPerpetual,
        TradFi(AssetClass),
        Delivery,
    }

    if symbol.status != BinanceTradingStatus::Trading {
        anyhow::bail!(
            "Symbol '{}' is not trading (status: {:?})",
            symbol.symbol,
            symbol.status
        );
    }

    let contract_kind = match symbol.contract_type.as_str() {
        CONTRACT_TYPE_PERPETUAL => ContractKind::CryptoPerpetual,
        CONTRACT_TYPE_TRADIFI_PERPETUAL => ContractKind::TradFi(parse_tradifi_asset_class(symbol)?),
        CONTRACT_TYPE_CURRENT_WEEK
        | CONTRACT_TYPE_NEXT_WEEK
        | CONTRACT_TYPE_CURRENT_MONTH
        | CONTRACT_TYPE_NEXT_MONTH
        | CONTRACT_TYPE_CURRENT_QUARTER
        | CONTRACT_TYPE_NEXT_QUARTER => ContractKind::Delivery,
        _ => anyhow::bail!(
            "Unsupported USD-M contract type '{}' for symbol '{}'",
            symbol.contract_type,
            symbol.symbol,
        ),
    };

    let quote_currency = parse_instrument_currency(symbol.quote_asset.as_str())?;
    let settlement_currency = parse_instrument_currency(symbol.margin_asset.as_str())?;

    let instrument_id = format_instrument_id(&symbol.symbol, BinanceProductType::UsdM);
    let raw_symbol = Symbol::new(symbol.symbol.as_str());

    let price_filter = get_filter(&symbol.filters, "PRICE_FILTER")
        .context("Missing PRICE_FILTER in symbol filters")?;

    let tick_size = parse_filter_price(price_filter, "tickSize")?;
    if tick_size.is_zero() {
        anyhow::bail!(
            "Invalid tickSize of 0 for symbol '{}', cannot create instrument",
            symbol.symbol,
        );
    }
    let max_price = parse_filter_price(price_filter, "maxPrice").ok();
    let min_price = parse_filter_price(price_filter, "minPrice").ok();

    let lot_filter =
        get_filter(&symbol.filters, "LOT_SIZE").context("Missing LOT_SIZE in symbol filters")?;

    let step_size = parse_filter_quantity(lot_filter, "stepSize")?;
    let max_quantity = parse_filter_quantity(lot_filter, "maxQty").ok();
    let min_quantity = parse_filter_quantity(lot_filter, "minQty").ok();

    let min_notional = parse_futures_min_notional(&symbol.filters, quote_currency)?;

    let contract_info = Params::new(
        [(
            CONTRACT_TYPE_INFO_KEY.to_owned(),
            serde_json::Value::from(symbol.contract_type.as_str()),
        )]
        .into_iter()
        .collect(),
    );

    let margin_maint = Decimal::new(1, 1);

    match contract_kind {
        ContractKind::TradFi(asset_class) => {
            let instrument = PerpetualContract::builder()
                .instrument_id(instrument_id)
                .raw_symbol(raw_symbol)
                .underlying(symbol.base_asset)
                .asset_class(asset_class)
                .quote_currency(quote_currency)
                .settlement_currency(settlement_currency)
                .is_inverse(false)
                .price_precision(tick_size.precision)
                .size_precision(step_size.precision)
                .price_increment(tick_size)
                .size_increment(step_size)
                .lot_size(step_size)
                .maybe_max_quantity(max_quantity)
                .maybe_min_quantity(min_quantity)
                .maybe_min_notional(min_notional)
                .maybe_max_price(max_price)
                .maybe_min_price(min_price)
                .margin_init(Decimal::ONE)
                .margin_maint(margin_maint)
                .info(contract_info)
                .ts_event(ts_event)
                .ts_init(ts_init)
                .build()?;
            Ok(InstrumentAny::PerpetualContract(instrument))
        }
        ContractKind::CryptoPerpetual => {
            let instrument = CryptoPerpetual::builder()
                .instrument_id(instrument_id)
                .raw_symbol(raw_symbol)
                .base_currency(parse_instrument_currency(symbol.base_asset.as_str())?)
                .quote_currency(quote_currency)
                .settlement_currency(settlement_currency)
                .is_inverse(false)
                .price_precision(tick_size.precision)
                .size_precision(step_size.precision)
                .price_increment(tick_size)
                .size_increment(step_size)
                .lot_size(step_size)
                .maybe_max_quantity(max_quantity)
                .maybe_min_quantity(min_quantity)
                .maybe_min_notional(min_notional)
                .maybe_max_price(max_price)
                .maybe_min_price(min_price)
                .margin_init(Decimal::ONE)
                .margin_maint(margin_maint)
                .info(contract_info)
                .ts_event(ts_event)
                .ts_init(ts_init)
                .build()?;
            Ok(InstrumentAny::CryptoPerpetual(instrument))
        }
        ContractKind::Delivery => {
            let activation_ns = parse_millis(symbol.onboard_date, "Futures onboardDate")?;
            let expiration_ns = parse_millis(symbol.delivery_date, "Futures deliveryDate")?;
            let instrument = CryptoFuture::builder()
                .instrument_id(instrument_id)
                .raw_symbol(raw_symbol)
                .underlying(parse_instrument_currency(symbol.base_asset.as_str())?)
                .quote_currency(quote_currency)
                .settlement_currency(settlement_currency)
                .is_inverse(false)
                .activation_ns(activation_ns)
                .expiration_ns(expiration_ns)
                .price_precision(tick_size.precision)
                .size_precision(step_size.precision)
                .price_increment(tick_size)
                .size_increment(step_size)
                .lot_size(step_size)
                .maybe_max_quantity(max_quantity)
                .maybe_min_quantity(min_quantity)
                .maybe_min_notional(min_notional)
                .maybe_max_price(max_price)
                .maybe_min_price(min_price)
                .margin_init(Decimal::ONE)
                .margin_maint(margin_maint)
                .info(contract_info)
                .ts_event(ts_event)
                .ts_init(ts_init)
                .build()?;
            Ok(InstrumentAny::CryptoFuture(instrument))
        }
    }
}

/// Parses a COIN-M Futures symbol definition into a Nautilus crypto futures instrument.
///
/// COIN-M perpetuals are inverse contracts settled in base currency (e.g., BTC).
///
/// # Errors
///
/// Returns an error if:
/// - Required filter values are missing (`PRICE_FILTER`, `LOT_SIZE`).
/// - Price or quantity values cannot be parsed.
/// - The contract type is not a supported perpetual or quarterly delivery contract.
/// - The contract is not in TRADING status.
pub fn parse_coinm_instrument(
    symbol: &BinanceFuturesCoinSymbol,
    ts_event: UnixNanos,
    ts_init: UnixNanos,
) -> anyhow::Result<InstrumentAny> {
    parse_coinm_instrument_with_fees(symbol, ts_event, ts_init)
}

pub(crate) fn parse_coinm_instrument_with_fees(
    symbol: &BinanceFuturesCoinSymbol,
    ts_event: UnixNanos,
    ts_init: UnixNanos,
) -> anyhow::Result<InstrumentAny> {
    if symbol.contract_status != Some(BinanceContractStatus::Trading) {
        anyhow::bail!(
            "Symbol '{}' is not trading (status: {:?})",
            symbol.symbol,
            symbol.contract_status
        );
    }

    let is_perpetual = symbol.contract_type == CONTRACT_TYPE_PERPETUAL;
    let is_delivery = matches!(
        symbol.contract_type.as_str(),
        CONTRACT_TYPE_CURRENT_QUARTER | CONTRACT_TYPE_NEXT_QUARTER
    );

    if !is_perpetual && !is_delivery {
        anyhow::bail!(
            "Unsupported COIN-M contract type '{}' for symbol '{}'",
            symbol.contract_type,
            symbol.symbol,
        );
    }

    let base_currency = parse_instrument_currency(symbol.base_asset.as_str())?;
    let quote_currency = parse_instrument_currency(symbol.quote_asset.as_str())?;

    // COIN-M contracts are settled in the base currency (inverse)
    let settlement_currency = parse_instrument_currency(symbol.margin_asset.as_str())?;

    let instrument_id = format_instrument_id(&symbol.symbol, BinanceProductType::CoinM);
    let raw_symbol = Symbol::new(symbol.symbol.as_str());

    let price_filter = get_filter(&symbol.filters, "PRICE_FILTER")
        .context("Missing PRICE_FILTER in symbol filters")?;

    let tick_size = parse_filter_price(price_filter, "tickSize")?;
    if tick_size.is_zero() {
        anyhow::bail!(
            "Invalid tickSize of 0 for symbol '{}', cannot create instrument",
            symbol.symbol,
        );
    }
    let max_price = parse_filter_price(price_filter, "maxPrice").ok();
    let min_price = parse_filter_price(price_filter, "minPrice").ok();

    let lot_filter =
        get_filter(&symbol.filters, "LOT_SIZE").context("Missing LOT_SIZE in symbol filters")?;

    let step_size = parse_filter_quantity(lot_filter, "stepSize")?;
    let max_quantity = parse_filter_quantity(lot_filter, "maxQty").ok();
    let min_quantity = parse_filter_quantity(lot_filter, "minQty").ok();

    // COIN-M has contract_size as the multiplier
    let multiplier = Quantity::from_decimal(Decimal::from(symbol.contract_size))
        .context("Invalid COIN-M contractSize")?;

    let min_notional = parse_futures_min_notional(&symbol.filters, quote_currency)?;

    let contract_info = Params::new(
        [(
            CONTRACT_TYPE_INFO_KEY.to_owned(),
            serde_json::Value::from(symbol.contract_type.as_str()),
        )]
        .into_iter()
        .collect(),
    );

    let margin_maint = Decimal::new(1, 1);

    if is_perpetual {
        let instrument = CryptoPerpetual::builder()
            .instrument_id(instrument_id)
            .raw_symbol(raw_symbol)
            .base_currency(base_currency)
            .quote_currency(quote_currency)
            .settlement_currency(settlement_currency)
            .is_inverse(true)
            .price_precision(tick_size.precision)
            .size_precision(step_size.precision)
            .price_increment(tick_size)
            .size_increment(step_size)
            .multiplier(multiplier)
            .lot_size(step_size)
            .maybe_max_quantity(max_quantity)
            .maybe_min_quantity(min_quantity)
            .maybe_min_notional(min_notional)
            .maybe_max_price(max_price)
            .maybe_min_price(min_price)
            .margin_init(Decimal::ONE)
            .margin_maint(margin_maint)
            .info(contract_info)
            .ts_event(ts_event)
            .ts_init(ts_init)
            .build()?;
        Ok(InstrumentAny::CryptoPerpetual(instrument))
    } else {
        let activation_ns = parse_millis(symbol.onboard_date, "Futures onboardDate")?;
        let expiration_ns = parse_millis(symbol.delivery_date, "Futures deliveryDate")?;
        let instrument = CryptoFuture::builder()
            .instrument_id(instrument_id)
            .raw_symbol(raw_symbol)
            .underlying(base_currency)
            .quote_currency(quote_currency)
            .settlement_currency(settlement_currency)
            .is_inverse(true)
            .activation_ns(activation_ns)
            .expiration_ns(expiration_ns)
            .price_precision(tick_size.precision)
            .size_precision(step_size.precision)
            .price_increment(tick_size)
            .size_increment(step_size)
            .multiplier(multiplier)
            .lot_size(step_size)
            .maybe_max_quantity(max_quantity)
            .maybe_min_quantity(min_quantity)
            .maybe_min_notional(min_notional)
            .maybe_max_price(max_price)
            .maybe_min_price(min_price)
            .margin_init(Decimal::ONE)
            .margin_maint(margin_maint)
            .info(contract_info)
            .ts_event(ts_event)
            .ts_init(ts_init)
            .build()?;
        Ok(InstrumentAny::CryptoFuture(instrument))
    }
}

/// SBE status value for Trading.
const SBE_STATUS_TRADING: u8 = 0;

/// Converts an SBE `mantissa * 10^exponent` pair to a [`Decimal`] with exact integer scaling.
///
/// # Errors
///
/// Returns an error if the magnitude of a negative `exponent` exceeds [`Decimal`]'s maximum scale of 28, or if
/// scaling by a positive exponent overflows. The conversion does not wrap and does not replace a
/// nonzero mantissa with zero.
pub(crate) fn sbe_mantissa_to_decimal(mantissa: i64, exponent: i8) -> anyhow::Result<Decimal> {
    if exponent >= 0 {
        let mut value = Decimal::from(mantissa);
        for _ in 0..exponent {
            value = value.checked_mul(Decimal::TEN).ok_or_else(|| {
                anyhow::anyhow!("decimal overflow for mantissa {mantissa}, exponent {exponent}")
            })?;
        }

        Ok(value)
    } else {
        let scale = u32::from(exponent.unsigned_abs());
        Decimal::try_new(mantissa, scale).map_err(|e| {
            anyhow::anyhow!("invalid decimal for mantissa {mantissa}, exponent {exponent}: {e}")
        })
    }
}

/// Builds an account balance from free and locked decimals.
///
/// # Errors
///
/// Returns an error if `free + locked` overflows, or if the total, locked, or derived free amount
/// cannot be represented as [`Money`] for `currency`.
pub(crate) fn account_balance_from_free_locked(
    asset: &str,
    free: Decimal,
    locked: Decimal,
    currency: Currency,
) -> anyhow::Result<AccountBalance> {
    let total = free
        .checked_add(locked)
        .ok_or_else(|| anyhow::anyhow!("decimal overflow adding free and locked for {asset}"))?;
    AccountBalance::from_total_and_locked(total, locked, currency)
        .with_context(|| format!("failed to build account balance for {asset}"))
}

/// Derives the number of significant decimal places from an SBE mantissa/exponent pair.
///
/// Binance SBE encodes values as `mantissa * 10^exponent` where `exponent` is a global
/// fixed-point encoding parameter (typically -8), not the instrument's trading precision.
/// The actual precision is determined by how many trailing zeros the mantissa carries.
///
/// # Examples
///
/// - ETHUSDC `tick_size`: `mantissa=1_000_000`, exp=-8 → 0.01 → precision=2
/// - DOGEUSDT `tick_size`: `mantissa=1_000`, exp=-8 → 0.00001 → precision=5
/// - SHIBUSDT `tick_size`: `mantissa=1`, exp=-8 → 0.00000001 → precision=8
/// - BTCTRY `tick_size`: `mantissa=100_000_000`, exp=-8 → 1.0 → precision=0
fn sbe_mantissa_precision(mantissa: i64, exponent: i8) -> u8 {
    if mantissa == 0 {
        return 0;
    }
    let mut m = mantissa.abs();
    let mut trailing_zeros: i8 = 0;

    while m > 0 && m % 10 == 0 {
        m /= 10;
        trailing_zeros += 1;
    }
    (-exponent - trailing_zeros).max(0) as u8
}

/// Returns the price precision for a Spot instrument.
///
/// Binance sends Spot prices at the quote asset precision. This can be finer than the tick, because
/// orders resting before a tick change keep their original price.
///
/// A whole-number tick keeps its own precision. An increment of `1.00000000` reads as 8 decimals, so
/// `make_price` would stop rounding to the tick.
fn spot_price_precision(quote_asset_precision: u8, tick_precision: u8) -> u8 {
    if tick_precision == 0 {
        return 0;
    }

    quote_asset_precision.max(tick_precision)
}

/// Formats a Spot order price at the scale of the tick, keeping any decimals beyond it.
pub(crate) fn format_spot_order_price(price: Price, instrument: &InstrumentAny) -> String {
    let value = price.as_decimal();
    let decimals = value
        .normalize()
        .scale()
        .max(u32::from(instrument.min_price_increment_precision()))
        .min(u32::from(price.precision)) as usize;
    format!("{value:.decimals$}")
}

/// Parses an SBE price filter into `tick_size`, `max_price`, `min_price`.
fn parse_sbe_price_filter(
    filter: &BinancePriceFilterSbe,
    quote_asset_precision: u8,
) -> anyhow::Result<(Price, Option<Price>, Option<Price>)> {
    let precision = spot_price_precision(
        quote_asset_precision,
        sbe_mantissa_precision(filter.tick_size, filter.price_exponent),
    );

    let tick_size =
        Price::from_mantissa_exponent_checked(filter.tick_size, filter.price_exponent, precision)?;

    let max_price = if filter.max_price != 0 {
        Some(Price::from_mantissa_exponent_checked(
            filter.max_price,
            filter.price_exponent,
            precision,
        )?)
    } else {
        None
    };

    let min_price = if filter.min_price != 0 {
        Some(Price::from_mantissa_exponent_checked(
            filter.min_price,
            filter.price_exponent,
            precision,
        )?)
    } else {
        None
    };

    Ok((tick_size, max_price, min_price))
}

/// Parses an SBE lot size filter into `step_size`, `max_qty`, `min_qty`.
fn parse_sbe_lot_size_filter(
    filter: &BinanceLotSizeFilterSbe,
) -> anyhow::Result<(Quantity, Option<Quantity>, Option<Quantity>)> {
    let step_mantissa = u64::try_from(filter.step_size).context("Invalid SBE LOT_SIZE stepSize")?;
    let precision = sbe_mantissa_precision(filter.step_size, filter.qty_exponent);

    let step_size =
        Quantity::from_mantissa_exponent_checked(step_mantissa, filter.qty_exponent, precision)?;

    let max_qty = if filter.max_qty != 0 {
        Some(Quantity::from_mantissa_exponent_checked(
            u64::try_from(filter.max_qty).context("Invalid SBE LOT_SIZE maxQty")?,
            filter.qty_exponent,
            precision,
        )?)
    } else {
        None
    };

    let min_qty = if filter.min_qty != 0 {
        Some(Quantity::from_mantissa_exponent_checked(
            u64::try_from(filter.min_qty).context("Invalid SBE LOT_SIZE minQty")?,
            filter.qty_exponent,
            precision,
        )?)
    } else {
        None
    };

    Ok((step_size, max_qty, min_qty))
}

/// Parses a Binance Spot SBE symbol into a Nautilus `CurrencyPair` instrument.
///
/// # Errors
///
/// Returns an error if:
/// - Required filter values are missing (`PRICE_FILTER`, `LOT_SIZE`).
/// - Price or quantity values cannot be parsed.
/// - The symbol is not actively trading.
pub fn parse_spot_instrument_sbe(
    symbol: &BinanceSymbolSbe,
    ts_event: UnixNanos,
    ts_init: UnixNanos,
) -> anyhow::Result<InstrumentAny> {
    parse_spot_instrument_sbe_with_fees(symbol, ts_event, ts_init)
}

pub(crate) fn parse_spot_instrument_sbe_with_fees(
    symbol: &BinanceSymbolSbe,
    ts_event: UnixNanos,
    ts_init: UnixNanos,
) -> anyhow::Result<InstrumentAny> {
    if symbol.status != SBE_STATUS_TRADING {
        anyhow::bail!(
            "Symbol '{}' is not trading (status: {})",
            symbol.symbol,
            symbol.status
        );
    }

    let base_currency = parse_instrument_currency(&symbol.base_asset)?;
    let quote_currency = parse_instrument_currency(&symbol.quote_asset)?;

    let instrument_id = InstrumentId::new(
        Symbol::from_str_unchecked(&symbol.symbol),
        Venue::new(BINANCE),
    );
    let raw_symbol = Symbol::new(&symbol.symbol);

    let price_filter = symbol
        .filters
        .price_filter
        .as_ref()
        .context("Missing PRICE_FILTER in symbol filters")?;

    let (tick_size, max_price, min_price) =
        parse_sbe_price_filter(price_filter, symbol.quote_asset_precision)?;

    let lot_filter = symbol
        .filters
        .lot_size_filter
        .as_ref()
        .context("Missing LOT_SIZE in symbol filters")?;

    let (step_size, max_quantity, min_quantity) = parse_sbe_lot_size_filter(lot_filter)?;

    let (min_notional, max_notional) =
        parse_spot_notional_rules(&symbol.filters.notional_filters, quote_currency)?;

    // Spot has no leverage, use 1.0 margin
    let default_margin = Decimal::new(1, 0);

    let instrument = CurrencyPair::builder()
        .instrument_id(instrument_id)
        .raw_symbol(raw_symbol)
        .base_currency(base_currency)
        .quote_currency(quote_currency)
        .price_precision(tick_size.precision)
        .size_precision(step_size.precision)
        .price_increment(tick_size)
        .size_increment(step_size)
        .lot_size(step_size)
        .maybe_max_quantity(max_quantity)
        .maybe_min_quantity(min_quantity)
        .maybe_min_notional(min_notional)
        .maybe_max_notional(max_notional)
        .maybe_max_price(max_price)
        .maybe_min_price(min_price)
        .margin_init(default_margin)
        .margin_maint(default_margin)
        .ts_event(ts_event)
        .ts_init(ts_init)
        .build()?;

    Ok(InstrumentAny::CurrencyPair(instrument))
}

pub(crate) fn parse_spot_instrument_json_with_fees(
    symbol: &BinanceSymbolJson,
    ts_event: UnixNanos,
    ts_init: UnixNanos,
) -> anyhow::Result<InstrumentAny> {
    anyhow::ensure!(
        symbol.status == "TRADING",
        "Symbol '{}' is not trading (status: {})",
        symbol.symbol,
        symbol.status,
    );

    let price_filter = symbol
        .filters
        .iter()
        .find(|filter| filter.filter_type == "PRICE_FILTER")
        .context("Missing PRICE_FILTER in symbol filters")?;
    let lot_filter = symbol
        .filters
        .iter()
        .find(|filter| filter.filter_type == "LOT_SIZE")
        .context("Missing LOT_SIZE in symbol filters")?;

    let tick_size = decimal_price(
        price_filter
            .tick_size
            .as_deref()
            .context("Missing PRICE_FILTER tickSize")?,
    )?;
    anyhow::ensure!(!tick_size.is_zero(), "Invalid tickSize of 0");
    let tick_size = Price::from_decimal_dp(
        tick_size.as_decimal(),
        spot_price_precision(symbol.quote_asset_precision, tick_size.precision),
    )?;
    let step_size = decimal_quantity(
        lot_filter
            .step_size
            .as_deref()
            .context("Missing LOT_SIZE stepSize")?,
    )?;
    anyhow::ensure!(!step_size.is_zero(), "Invalid stepSize of 0");

    let quote_currency = parse_instrument_currency(&symbol.quote_asset)?;
    let mut rules = Vec::new();

    for filter in &symbol.filters {
        if !matches!(filter.filter_type.as_str(), "MIN_NOTIONAL" | "NOTIONAL") {
            continue;
        }

        let range = filter.filter_type == "NOTIONAL";

        rules.push(BinanceNotionalFilter {
            min: Decimal::from_str_exact(
                filter
                    .min_notional
                    .as_deref()
                    .context("missing minNotional")?,
            )?,

            max: if range {
                Some(Decimal::from_str_exact(
                    filter
                        .max_notional
                        .as_deref()
                        .context("missing maxNotional")?,
                )?)
            } else {
                None
            },

            apply_min_to_market: if range {
                filter.apply_min_to_market
            } else {
                filter.apply_to_market
            }
            .context("missing minimum notional market flag")?,

            apply_max_to_market: range
                && filter
                    .apply_max_to_market
                    .context("missing applyMaxToMarket")?,

            avg_price_mins: filter.avg_price_mins.context("missing avgPriceMins")?,
        });
    }

    let (min_notional, max_notional) = parse_spot_notional_rules(&rules, quote_currency)?;

    let instrument = CurrencyPair::builder()
        .instrument_id(InstrumentId::new(
            Symbol::from_str_unchecked(&symbol.symbol),
            Venue::new(BINANCE),
        ))
        .raw_symbol(Symbol::new(&symbol.symbol))
        .base_currency(parse_instrument_currency(&symbol.base_asset)?)
        .quote_currency(quote_currency)
        .maybe_min_notional(min_notional)
        .maybe_max_notional(max_notional)
        .price_precision(tick_size.precision)
        .size_precision(step_size.precision)
        .price_increment(tick_size)
        .size_increment(step_size)
        .lot_size(step_size)
        .maybe_max_quantity(optional_decimal_quantity(
            lot_filter.max_qty.as_deref(),
            step_size.precision,
        )?)
        .maybe_min_quantity(optional_decimal_quantity(
            lot_filter.min_qty.as_deref(),
            step_size.precision,
        )?)
        .maybe_max_price(optional_decimal_price(
            price_filter.max_price.as_deref(),
            tick_size.precision,
        )?)
        .maybe_min_price(optional_decimal_price(
            price_filter.min_price.as_deref(),
            tick_size.precision,
        )?)
        .margin_init(Decimal::ONE)
        .margin_maint(Decimal::ONE)
        .ts_event(ts_event)
        .ts_init(ts_init)
        .build()?;

    Ok(InstrumentAny::CurrencyPair(instrument))
}

fn parse_spot_notional_rules(
    rules: &[BinanceNotionalFilter],
    currency: Currency,
) -> anyhow::Result<(Option<Money>, Option<Money>)> {
    let mut minimum: Option<Decimal> = None;
    let mut maximum: Option<Decimal> = None;
    for rule in rules {
        anyhow::ensure!(rule.min >= Decimal::ZERO, "negative minimum notional");
        minimum = Some(minimum.map_or(rule.min, |min| min.max(rule.min)));

        if let Some(max) = rule.max {
            anyhow::ensure!(max >= rule.min, "maximum notional is below minimum");
            maximum = Some(maximum.map_or(max, |current| current.min(max)));
        }
    }

    if let (Some(min), Some(max)) = (minimum, maximum) {
        anyhow::ensure!(min <= max, "conflicting notional bounds");
    }
    Ok((
        minimum
            .map(|value| Money::from_decimal(value, currency))
            .transpose()?,
        maximum
            .map(|value| Money::from_decimal(value, currency))
            .transpose()?,
    ))
}

fn decimal_price(value: &str) -> anyhow::Result<Price> {
    let decimal = Decimal::from_str_exact(value)?.normalize();
    let precision = u8::try_from(decimal.scale()).context("price precision exceeds u8")?;
    Ok(Price::from_decimal_dp(decimal, precision)?)
}

fn decimal_quantity(value: &str) -> anyhow::Result<Quantity> {
    let decimal = Decimal::from_str_exact(value)?.normalize();
    let precision = u8::try_from(decimal.scale()).context("quantity precision exceeds u8")?;
    Ok(Quantity::from_decimal_dp(decimal, precision)?)
}

fn optional_decimal_price(value: Option<&str>, precision: u8) -> anyhow::Result<Option<Price>> {
    let Some(value) = value else {
        return Ok(None);
    };
    let decimal = Decimal::from_str_exact(value)?;
    if decimal.is_zero() {
        return Ok(None);
    }
    Ok(Some(Price::from_decimal_dp(decimal, precision)?))
}

fn optional_decimal_quantity(
    value: Option<&str>,
    precision: u8,
) -> anyhow::Result<Option<Quantity>> {
    let Some(value) = value else {
        return Ok(None);
    };
    let decimal = Decimal::from_str_exact(value)?;
    if decimal.is_zero() {
        return Ok(None);
    }
    Ok(Some(Quantity::from_decimal_dp(decimal, precision)?))
}

/// Parses Binance SBE trades into Nautilus `TradeTick` objects.
///
/// Uses mantissa/exponent encoding from SBE to construct proper Price and Quantity.
///
/// # Errors
///
/// Returns an error if any trade cannot be parsed.
pub fn parse_spot_trades_sbe(
    trades: &BinanceTrades,
    instrument: &InstrumentAny,
    ts_init: UnixNanos,
) -> anyhow::Result<Vec<TradeTick>> {
    parse_spot_trades_sbe_with_ts_init(trades, instrument, Some(ts_init))
}

pub(crate) fn parse_spot_trades_sbe_with_ts_init(
    trades: &BinanceTrades,
    instrument: &InstrumentAny,
    ts_init: Option<UnixNanos>,
) -> anyhow::Result<Vec<TradeTick>> {
    let instrument_id = instrument.id();
    let price_precision = instrument.price_precision();
    let size_precision = instrument.size_precision();

    let mut result = Vec::with_capacity(trades.trades.len());

    for trade in &trades.trades {
        let price = Price::from_mantissa_exponent_checked(
            trade.price_mantissa,
            trades.price_exponent,
            price_precision,
        )?;
        let qty_mantissa = u64::try_from(trade.qty_mantissa)
            .with_context(|| format!("invalid Spot trade quantity for trade {}", trade.id))?;
        let size = Quantity::from_mantissa_exponent_checked(
            qty_mantissa,
            trades.qty_exponent,
            size_precision,
        )?;

        // is_buyer_maker means the buyer was the maker, so the aggressor was selling
        let aggressor_side = if trade.is_buyer_maker {
            AggressorSide::Sell
        } else {
            AggressorSide::Buy
        };

        // SBE trade timestamps are in microseconds
        let ts_event = parse_micros(trade.time, "Spot SBE trade time")?;

        let tick = TradeTick::new_checked(
            instrument_id,
            price,
            size,
            aggressor_side,
            TradeId::new(trade.id.to_string()),
            ts_event,
            ts_init.unwrap_or(ts_event),
        )
        .with_context(|| format!("invalid Spot trade id {}", trade.id))?;

        result.push(tick);
    }

    Ok(result)
}

/// Maps Binance SBE order status to Nautilus order status.
///
/// # Errors
///
/// Returns an error if the venue value is unknown or absent.
pub fn map_order_status_sbe(status: SbeOrderStatus) -> anyhow::Result<OrderStatus> {
    Ok(match status {
        SbeOrderStatus::New => OrderStatus::Accepted,
        SbeOrderStatus::PendingNew => OrderStatus::Submitted,
        SbeOrderStatus::PartiallyFilled => OrderStatus::PartiallyFilled,
        SbeOrderStatus::Filled => OrderStatus::Filled,
        SbeOrderStatus::Canceled => OrderStatus::Canceled,
        SbeOrderStatus::PendingCancel => OrderStatus::PendingCancel,
        SbeOrderStatus::Rejected => OrderStatus::Rejected,
        SbeOrderStatus::Expired | SbeOrderStatus::ExpiredInMatch => OrderStatus::Expired,
        SbeOrderStatus::Unknown | SbeOrderStatus::NonRepresentable | SbeOrderStatus::NullVal => {
            anyhow::bail!("unknown Binance SBE order status")
        }
    })
}

/// Maps Binance SBE order type to Nautilus order type.
///
/// # Errors
///
/// Returns an error if the venue value is unknown or absent.
pub fn map_order_type_sbe(order_type: SbeOrderType) -> anyhow::Result<OrderType> {
    Ok(match order_type {
        SbeOrderType::Market => OrderType::Market,
        SbeOrderType::Limit | SbeOrderType::LimitMaker => OrderType::Limit,
        SbeOrderType::StopLoss => OrderType::StopMarket,
        SbeOrderType::StopLossLimit => OrderType::StopLimit,
        SbeOrderType::TakeProfit => OrderType::MarketIfTouched,
        SbeOrderType::TakeProfitLimit => OrderType::LimitIfTouched,
        SbeOrderType::NonRepresentable | SbeOrderType::NullVal => {
            anyhow::bail!("unknown Binance SBE order type")
        }
    })
}

/// Maps Binance SBE order side to Nautilus order side.
#[must_use]
pub const fn map_order_side_sbe(side: SbeOrderSide) -> Option<OrderSide> {
    match side {
        SbeOrderSide::Buy => Some(OrderSide::Buy),
        SbeOrderSide::Sell => Some(OrderSide::Sell),
        SbeOrderSide::NonRepresentable | SbeOrderSide::NullVal => None,
    }
}

/// Maps Binance SBE time in force to Nautilus time in force.
///
/// # Errors
///
/// Returns an error if the venue value is unknown or absent.
pub fn map_time_in_force_sbe(tif: SbeTimeInForce) -> anyhow::Result<TimeInForce> {
    Ok(match tif {
        SbeTimeInForce::Gtc => TimeInForce::Gtc,
        SbeTimeInForce::Ioc => TimeInForce::Ioc,
        SbeTimeInForce::Fok => TimeInForce::Fok,
        SbeTimeInForce::NonRepresentable | SbeTimeInForce::NullVal => {
            anyhow::bail!("unknown Binance SBE time in force")
        }
    })
}

/// Parses a Binance SBE order response into a Nautilus `OrderStatusReport`.
///
/// # Errors
///
/// Returns an error if any field cannot be parsed.
pub fn parse_order_status_report_sbe(
    order: &BinanceOrderResponse,
    account_id: AccountId,
    instrument: &InstrumentAny,
    broker_id: &str,
    ts_init: UnixNanos,
) -> anyhow::Result<OrderStatusReport> {
    let instrument_id = instrument.id();
    let price_precision = instrument.price_precision();
    let size_precision = instrument.size_precision();

    let price = if order.price_mantissa != 0 {
        Some(Price::from_mantissa_exponent(
            order.price_mantissa,
            order.price_exponent,
            price_precision,
        ))
    } else {
        None
    };

    let quantity = Quantity::from_mantissa_exponent(
        order.orig_qty_mantissa as u64,
        order.qty_exponent,
        size_precision,
    );
    let filled_qty = Quantity::from_mantissa_exponent(
        order.executed_qty_mantissa as u64,
        order.qty_exponent,
        size_precision,
    );

    // Calculate average price from cumulative quote qty / executed qty
    // This requires decimal arithmetic since we're dividing two mantissas
    let avg_px = if order.executed_qty_mantissa > 0 {
        let quote_exp = (order.price_exponent as i32) + (order.qty_exponent as i32);
        let cum_quote_dec = Decimal::new(order.cummulative_quote_qty_mantissa, (-quote_exp) as u32);
        let filled_dec = Decimal::new(
            order.executed_qty_mantissa,
            (-order.qty_exponent as i32) as u32,
        );
        let avg_dec = cum_quote_dec / filled_dec;
        Some(
            Price::from_decimal_dp(avg_dec, price_precision)
                .unwrap_or(Price::zero(price_precision)),
        )
    } else {
        None
    };

    // Parse trigger price for stop orders
    let trigger_price = order.stop_price_mantissa.and_then(|mantissa| {
        if mantissa != 0 {
            Some(Price::from_mantissa_exponent(
                mantissa,
                order.price_exponent,
                price_precision,
            ))
        } else {
            None
        }
    });

    // Map enums
    let order_status = map_order_status_sbe(order.status)?;
    let order_type = map_order_type_sbe(order.order_type)?;
    let order_side = map_order_side_sbe(order.side);
    let time_in_force = map_time_in_force_sbe(order.time_in_force)?;

    // Determine trigger type for stop orders
    let trigger_type = if trigger_price.is_some() {
        Some(TriggerType::LastPrice)
    } else {
        None
    };

    // Parse timestamps (SBE uses microseconds)
    let ts_event = parse_micros(order.update_time, "Spot SBE order update time")?;

    // Build order list ID if present
    let order_list_id = order.order_list_id.and_then(|id| {
        if id > 0 {
            Some(OrderListId::new(id.to_string()))
        } else {
            None
        }
    });

    // Determine post-only (limit maker orders are post-only)
    let post_only = order.order_type == SbeOrderType::LimitMaker;

    // Parse order creation time (SBE uses microseconds)
    let ts_accepted = parse_micros(order.time, "Spot SBE order time")?;

    let mut report = OrderStatusReport::new(
        account_id,
        instrument_id,
        Some(decode_client_order_id(&order.client_order_id, broker_id)?),
        VenueOrderId::new(order.order_id.to_string()),
        order_side,
        order_type,
        time_in_force,
        order_status,
        quantity,
        filled_qty,
        ts_accepted,
        ts_event,
        ts_init,
        None, // report_id (auto-generated)
    );

    // Apply optional fields using builder methods
    if let Some(p) = price {
        report = report.with_price(p);
    }

    if let Some(ap) = avg_px {
        report = report.with_avg_px(ap.as_decimal());
    }

    if let Some(tp) = trigger_price {
        report = report.with_trigger_price(tp);
    }

    if let Some(tt) = trigger_type {
        report = report.with_trigger_type(tt);
    }

    if let Some(oli) = order_list_id {
        report = report.with_order_list_id(oli);
    }

    if post_only {
        report = report.with_post_only(true);
    }

    Ok(report)
}

/// Parses a Binance new order response (SBE) into a Nautilus `OrderStatusReport`.
///
/// # Errors
///
/// Returns an error if any field cannot be parsed.
pub fn parse_new_order_response_sbe(
    response: &BinanceNewOrderResponse,
    account_id: AccountId,
    instrument: &InstrumentAny,
    broker_id: &str,
    ts_init: UnixNanos,
) -> anyhow::Result<OrderStatusReport> {
    let instrument_id = instrument.id();
    let price_precision = instrument.price_precision();
    let size_precision = instrument.size_precision();

    let price = if response.price_mantissa != 0 {
        Some(Price::from_mantissa_exponent(
            response.price_mantissa,
            response.price_exponent,
            price_precision,
        ))
    } else {
        None
    };

    let quantity = Quantity::from_mantissa_exponent(
        response.orig_qty_mantissa as u64,
        response.qty_exponent,
        size_precision,
    );
    let filled_qty = Quantity::from_mantissa_exponent(
        response.executed_qty_mantissa as u64,
        response.qty_exponent,
        size_precision,
    );

    // Calculate average price from cumulative quote qty / executed qty
    // This requires decimal arithmetic since we're dividing two mantissas
    let avg_px = if response.executed_qty_mantissa > 0 {
        let quote_exp = (response.price_exponent as i32) + (response.qty_exponent as i32);
        let cum_quote_dec =
            Decimal::new(response.cummulative_quote_qty_mantissa, (-quote_exp) as u32);
        let filled_dec = Decimal::new(
            response.executed_qty_mantissa,
            (-response.qty_exponent as i32) as u32,
        );
        let avg_dec = cum_quote_dec / filled_dec;
        Some(
            Price::from_decimal_dp(avg_dec, price_precision)
                .unwrap_or(Price::zero(price_precision)),
        )
    } else {
        None
    };

    let trigger_price = response.stop_price_mantissa.and_then(|mantissa| {
        if mantissa != 0 {
            Some(Price::from_mantissa_exponent(
                mantissa,
                response.price_exponent,
                price_precision,
            ))
        } else {
            None
        }
    });

    let order_status = map_order_status_sbe(response.status)?;
    let order_type = map_order_type_sbe(response.order_type)?;
    let order_side = map_order_side_sbe(response.side);
    let time_in_force = map_time_in_force_sbe(response.time_in_force)?;

    let trigger_type = if trigger_price.is_some() {
        Some(TriggerType::LastPrice)
    } else {
        None
    };

    // SBE uses microseconds; for new orders transact_time is both creation and event time
    let ts_event = parse_micros(response.transact_time, "Spot SBE transaction time")?;
    let ts_accepted = ts_event;

    let order_list_id = response.order_list_id.and_then(|id| {
        if id > 0 {
            Some(OrderListId::new(id.to_string()))
        } else {
            None
        }
    });

    // Limit maker orders are post-only
    let post_only = response.order_type == SbeOrderType::LimitMaker;

    let mut report = OrderStatusReport::new(
        account_id,
        instrument_id,
        Some(decode_client_order_id(
            &response.client_order_id,
            broker_id,
        )?),
        VenueOrderId::new(response.order_id.to_string()),
        order_side,
        order_type,
        time_in_force,
        order_status,
        quantity,
        filled_qty,
        ts_accepted,
        ts_event,
        ts_init,
        None,
    );

    if let Some(p) = price {
        report = report.with_price(p);
    }

    if let Some(ap) = avg_px {
        report = report.with_avg_px(ap.as_decimal());
    }

    if let Some(tp) = trigger_price {
        report = report.with_trigger_price(tp);
    }

    if let Some(tt) = trigger_type {
        report = report.with_trigger_type(tt);
    }

    if let Some(oli) = order_list_id {
        report = report.with_order_list_id(oli);
    }

    if post_only {
        report = report.with_post_only(true);
    }

    Ok(report)
}

/// Parses a Binance SBE account trade into a Nautilus `FillReport`.
///
/// # Errors
///
/// Returns an error if any field cannot be parsed.
pub fn parse_fill_report_sbe(
    trade: &BinanceAccountTrade,
    account_id: AccountId,
    instrument: &InstrumentAny,
    commission_currency: Currency,
    ts_init: UnixNanos,
) -> anyhow::Result<FillReport> {
    let instrument_id = instrument.id();
    let price_precision = instrument.price_precision();
    let size_precision = instrument.size_precision();

    let last_px =
        Price::from_mantissa_exponent(trade.price_mantissa, trade.price_exponent, price_precision);
    let last_qty = Quantity::from_mantissa_exponent(
        trade.qty_mantissa as u64,
        trade.qty_exponent,
        size_precision,
    );

    let comm_exp = trade.commission_exponent as i32;
    let comm_dec = Decimal::new(trade.commission_mantissa, (-comm_exp) as u32);
    let commission = Money::from_decimal(comm_dec, commission_currency)?;

    // Determine order side from is_buyer
    let order_side = if trade.is_buyer {
        OrderSide::Buy
    } else {
        OrderSide::Sell
    };

    // Determine liquidity side from is_maker
    let liquidity_side = if trade.is_maker {
        LiquiditySide::Maker
    } else {
        LiquiditySide::Taker
    };

    // Parse timestamp (SBE uses microseconds)
    let ts_event = parse_micros(trade.time, "Spot SBE account trade time")?;

    Ok(FillReport::new(
        account_id,
        instrument_id,
        VenueOrderId::new(trade.order_id.to_string()),
        TradeId::new(trade.id.to_string()),
        order_side,
        last_qty,
        last_px,
        commission,
        liquidity_side,
        None, // client_order_id (not in account trades response)
        None, // venue_position_id
        ts_event,
        ts_init,
        None, // report_id
    ))
}

/// Parses Binance klines (candlesticks) into Nautilus Bar objects.
///
/// # Errors
///
/// Returns an error if any kline cannot be parsed.
pub fn parse_klines_to_binance_bars(
    klines: &BinanceKlines,
    bar_type: BarType,
    instrument: &InstrumentAny,
    ts_init: UnixNanos,
) -> anyhow::Result<Vec<BinanceBar>> {
    let mut bars = Vec::with_capacity(klines.klines.len());
    parse_klines_into_binance_bars(klines, bar_type, instrument, ts_init, &mut bars)?;
    Ok(bars)
}

pub(crate) fn parse_klines_into_binance_bars(
    klines: &BinanceKlines,
    bar_type: BarType,
    instrument: &InstrumentAny,
    ts_init: UnixNanos,
    bars: &mut Vec<BinanceBar>,
) -> anyhow::Result<()> {
    if klines.klines.is_empty() {
        return Ok(());
    }

    let price_precision = instrument.price_precision();
    let size_precision = instrument.size_precision();
    let price_scale = u32::try_from(-i32::from(klines.price_exponent))
        .context("invalid Spot kline price exponent")?;
    let qty_scale = u32::try_from(-i32::from(klines.qty_exponent))
        .context("invalid Spot kline quantity exponent")?;

    for kline in &klines.klines {
        anyhow::ensure!(
            ![
                kline.open_price,
                kline.high_price,
                kline.low_price,
                kline.close_price
            ]
            .contains(&i64::MIN),
            "null price in Spot kline {}",
            kline.open_time,
        );

        let open = Price::from_mantissa_exponent_checked(
            kline.open_price,
            klines.price_exponent,
            price_precision,
        )?;
        let high = Price::from_mantissa_exponent_checked(
            kline.high_price,
            klines.price_exponent,
            price_precision,
        )?;
        let low = Price::from_mantissa_exponent_checked(
            kline.low_price,
            klines.price_exponent,
            price_precision,
        )?;
        let close = Price::from_mantissa_exponent_checked(
            kline.close_price,
            klines.price_exponent,
            price_precision,
        )?;

        let volume_mantissa = i128::from_le_bytes(kline.volume);
        let volume_dec = Decimal::try_from_i128_with_scale(volume_mantissa, qty_scale)
            .context("invalid Spot kline volume")?;
        let volume = Quantity::from_decimal_dp(volume_dec, size_precision)?;

        let quote_volume =
            Decimal::try_from_i128_with_scale(i128::from_le_bytes(kline.quote_volume), price_scale)
                .context("invalid Spot kline quote volume")?;
        let taker_buy_base_volume = Decimal::try_from_i128_with_scale(
            i128::from_le_bytes(kline.taker_buy_base_volume),
            qty_scale,
        )
        .context("invalid Spot kline taker buy base volume")?;
        let taker_buy_quote_volume = Decimal::try_from_i128_with_scale(
            i128::from_le_bytes(kline.taker_buy_quote_volume),
            price_scale,
        )
        .context("invalid Spot kline taker buy quote volume")?;

        let count = u64::try_from(kline.num_trades).map_err(|_| {
            anyhow::anyhow!("invalid negative kline trade count {}", kline.num_trades)
        })?;
        let ts_event = parse_micros(kline.close_time, "Spot SBE kline close time")?;

        let bar = BinanceBar::new(
            bar_type,
            open,
            high,
            low,
            close,
            volume,
            quote_volume,
            count,
            taker_buy_base_volume,
            taker_buy_quote_volume,
            ts_event,
            ts_init,
        );
        bars.push(bar);
    }

    Ok(())
}

/// Parses Binance SBE klines into core bars.
///
/// # Errors
///
/// Returns an error if any kline cannot be parsed.
pub fn parse_klines_to_bars(
    klines: &BinanceKlines,
    bar_type: BarType,
    instrument: &InstrumentAny,
    ts_init: UnixNanos,
) -> anyhow::Result<Vec<Bar>> {
    Ok(
        parse_klines_to_binance_bars(klines, bar_type, instrument, ts_init)?
            .into_iter()
            .map(|bar| bar.bar())
            .collect(),
    )
}

/// Converts a Nautilus bar specification to a Binance kline interval.
///
/// # Errors
///
/// Returns an error if the bar specification does not map to a supported
/// Binance kline interval.
pub fn bar_spec_to_binance_interval(
    bar_spec: BarSpecification,
) -> anyhow::Result<BinanceKlineInterval> {
    anyhow::ensure!(
        !matches!(bar_spec.price_type, PriceType::Mark | PriceType::Index),
        "Binance trade klines do not support {} bars",
        bar_spec.price_type
    );

    let step = bar_spec.step.get();
    let interval = match bar_spec.aggregation {
        BarAggregation::Second => match step {
            1 => BinanceKlineInterval::Second1,
            _ => anyhow::bail!("Unsupported second interval: {step}s"),
        },
        BarAggregation::Minute => match step {
            1 => BinanceKlineInterval::Minute1,
            3 => BinanceKlineInterval::Minute3,
            5 => BinanceKlineInterval::Minute5,
            15 => BinanceKlineInterval::Minute15,
            30 => BinanceKlineInterval::Minute30,
            _ => anyhow::bail!("Unsupported minute interval: {step}m"),
        },
        BarAggregation::Hour => match step {
            1 => BinanceKlineInterval::Hour1,
            2 => BinanceKlineInterval::Hour2,
            4 => BinanceKlineInterval::Hour4,
            6 => BinanceKlineInterval::Hour6,
            8 => BinanceKlineInterval::Hour8,
            12 => BinanceKlineInterval::Hour12,
            _ => anyhow::bail!("Unsupported hour interval: {step}h"),
        },
        BarAggregation::Day => match step {
            1 => BinanceKlineInterval::Day1,
            3 => BinanceKlineInterval::Day3,
            _ => anyhow::bail!("Unsupported day interval: {step}d"),
        },
        BarAggregation::Week => match step {
            1 => BinanceKlineInterval::Week1,
            _ => anyhow::bail!("Unsupported week interval: {step}w"),
        },
        BarAggregation::Month => match step {
            1 => BinanceKlineInterval::Month1,
            _ => anyhow::bail!("Unsupported month interval: {step}M"),
        },
        agg => anyhow::bail!("Unsupported bar aggregation for Binance: {agg:?}"),
    };

    Ok(interval)
}

pub(crate) fn quote_to_l1_deltas(quote: QuoteTick, sequence: u64) -> OrderBookDeltas {
    let bid_action = if quote.bid_size.is_zero() {
        BookAction::Delete
    } else {
        BookAction::Update
    };
    let ask_action = if quote.ask_size.is_zero() {
        BookAction::Delete
    } else {
        BookAction::Update
    };
    let bid = OrderBookDelta::new(
        quote.instrument_id,
        bid_action,
        BookOrder::new(OrderSide::Buy, quote.bid_price, quote.bid_size, 0),
        RecordFlag::F_MBP as u8,
        sequence,
        quote.ts_event,
        quote.ts_init,
    );
    let ask = OrderBookDelta::new(
        quote.instrument_id,
        ask_action,
        BookOrder::new(OrderSide::Sell, quote.ask_price, quote.ask_size, 0),
        RecordFlag::F_MBP as u8 | RecordFlag::F_LAST as u8,
        sequence,
        quote.ts_event,
        quote.ts_init,
    );

    OrderBookDeltas::new(quote.instrument_id, vec![bid, ask])
}

#[cfg(test)]
mod tests {
    use nautilus_model::identifiers::ClientOrderId;
    use rstest::rstest;
    use rust_decimal_macros::dec;
    use serde_json::json;
    use ustr::Ustr;

    use super::*;
    use crate::{
        common::{
            consts::BINANCE_NAUTILUS_SPOT_BROKER_ID,
            enums::{BinanceContractStatus, BinanceTradingStatus},
            testing::load_fixture_string,
        },
        spot::websocket::trading::{
            parse::parse_spot_exec_report_to_order_status, user_data::BinanceSpotExecutionReport,
        },
    };

    #[rstest]
    #[case(SbeOrderType::TakeProfit, "TAKE_PROFIT", OrderType::MarketIfTouched)]
    #[case(
        SbeOrderType::TakeProfitLimit,
        "TAKE_PROFIT_LIMIT",
        OrderType::LimitIfTouched
    )]
    #[case(SbeOrderType::StopLoss, "STOP_LOSS", OrderType::StopMarket)]
    #[case(SbeOrderType::StopLossLimit, "STOP_LOSS_LIMIT", OrderType::StopLimit)]
    fn test_sbe_order_type_matches_json_report(
        #[case] sbe_order_type: SbeOrderType,
        #[case] json_order_type: &str,
        #[case] expected: OrderType,
    ) {
        let json = load_fixture_string("spot/user_data_json/execution_report_new.json");
        let mut msg: BinanceSpotExecutionReport = serde_json::from_str(&json).unwrap();
        msg.order_type = json_order_type.to_string();
        let report = parse_spot_exec_report_to_order_status(
            &msg,
            InstrumentId::from("ETHUSDT.BINANCE"),
            2,
            5,
            sample_account_id(),
            false,
            UnixNanos::default(),
        )
        .unwrap();

        assert_eq!(report.order_type, expected);
        assert_eq!(
            map_order_type_sbe(sbe_order_type).unwrap(),
            report.order_type
        );
    }

    #[rstest]
    fn test_sbe_order_mappings_reject_unknown_values() {
        for status in [
            SbeOrderStatus::Unknown,
            SbeOrderStatus::NonRepresentable,
            SbeOrderStatus::NullVal,
        ] {
            assert_eq!(
                map_order_status_sbe(status).unwrap_err().to_string(),
                "unknown Binance SBE order status"
            );
        }

        for order_type in [SbeOrderType::NonRepresentable, SbeOrderType::NullVal] {
            assert_eq!(
                map_order_type_sbe(order_type).unwrap_err().to_string(),
                "unknown Binance SBE order type"
            );
        }

        for tif in [SbeTimeInForce::NonRepresentable, SbeTimeInForce::NullVal] {
            assert_eq!(
                map_time_in_force_sbe(tif).unwrap_err().to_string(),
                "unknown Binance SBE time in force"
            );
        }
    }

    #[rstest]
    fn test_quote_to_l1_deltas_maps_all_fields() {
        let instrument_id = InstrumentId::from("BTCUSDT.BINANCE");
        let ts_event = UnixNanos::from(1_700_000_000_000_000_001_u64);
        let ts_init = UnixNanos::from(1_700_000_000_000_000_002_u64);

        let quote = QuoteTick::new(
            instrument_id,
            Price::from("42000.01"),
            Price::from("42000.02"),
            Quantity::from("1.23456"),
            Quantity::from("2.34567"),
            ts_event,
            ts_init,
        );
        let expected = OrderBookDeltas::new(
            instrument_id,
            vec![
                OrderBookDelta::new(
                    instrument_id,
                    BookAction::Update,
                    BookOrder::new(
                        OrderSide::Buy,
                        Price::from("42000.01"),
                        Quantity::from("1.23456"),
                        0,
                    ),
                    RecordFlag::F_MBP as u8,
                    12345,
                    ts_event,
                    ts_init,
                ),
                OrderBookDelta::new(
                    instrument_id,
                    BookAction::Update,
                    BookOrder::new(
                        OrderSide::Sell,
                        Price::from("42000.02"),
                        Quantity::from("2.34567"),
                        0,
                    ),
                    RecordFlag::F_MBP as u8 | RecordFlag::F_LAST as u8,
                    12345,
                    ts_event,
                    ts_init,
                ),
            ],
        );

        let actual = quote_to_l1_deltas(quote, 12345);

        assert_eq!(actual, expected);
    }

    #[rstest]
    fn test_quote_to_l1_deltas_deletes_empty_sides() {
        let instrument_id = InstrumentId::from("BTCUSDT.BINANCE");
        let quote = QuoteTick::new(
            instrument_id,
            Price::from("42000.01"),
            Price::from("42000.02"),
            Quantity::from("0.00000"),
            Quantity::from("0.00000"),
            UnixNanos::from(1_700_000_000_000_000_001_u64),
            UnixNanos::from(1_700_000_000_000_000_002_u64),
        );

        let actual = quote_to_l1_deltas(quote, 12345);

        assert_eq!(actual.deltas[0].action, BookAction::Delete);
        assert_eq!(actual.deltas[1].action, BookAction::Delete);
    }

    #[rstest]
    #[case::positive("0.001", 8, Some(Quantity::from_decimal_dp(Decimal::from_str("0.001").unwrap(), 8).unwrap()))]
    #[case::trailing_zero("0.00100000", 8, Some(Quantity::from_decimal_dp(Decimal::from_str("0.001").unwrap(), 8).unwrap()))]
    #[case::zero("0", 8, None)]
    #[case::negative("-1", 8, None)]
    #[case::empty("", 8, None)]
    #[case::garbage("abc", 8, None)]
    fn test_parse_quantity_at_precision(
        #[case] raw: &str,
        #[case] precision: u8,
        #[case] expected: Option<Quantity>,
    ) {
        assert_eq!(parse_quantity_at_precision(raw, precision), expected);
    }

    #[rstest]
    #[case::positive("7100.50", 2, Some(Price::from_decimal_dp(Decimal::from_str("7100.50").unwrap(), 2).unwrap()))]
    #[case::high_precision("0.000000001", 9, Some(Price::from_decimal_dp(Decimal::from_str("0.000000001").unwrap(), 9).unwrap()))]
    #[case::zero("0", 2, None)]
    #[case::negative("-100", 2, None)]
    #[case::empty("", 2, None)]
    fn test_parse_price_at_precision(
        #[case] raw: &str,
        #[case] precision: u8,
        #[case] expected: Option<Price>,
    ) {
        assert_eq!(parse_price_at_precision(raw, precision), expected);
    }

    #[rstest]
    fn test_quantity_at_precision_re_precisions_via_decimal() {
        let original = Quantity::from_decimal_dp(Decimal::from_str("0.001").unwrap(), 3).unwrap();
        let widened = quantity_at_precision(original, 8).unwrap();
        let expected = Quantity::from_decimal_dp(Decimal::from_str("0.001").unwrap(), 8).unwrap();
        assert_eq!(widened, expected);
    }

    #[rstest]
    fn test_price_at_precision_re_precisions_via_decimal() {
        let original = Price::from_decimal_dp(Decimal::from_str("7100.5").unwrap(), 1).unwrap();
        let widened = price_at_precision(original, 8).unwrap();
        let expected = Price::from_decimal_dp(Decimal::from_str("7100.5").unwrap(), 8).unwrap();
        assert_eq!(widened, expected);
    }

    fn sample_usdm_symbol() -> BinanceFuturesUsdSymbol {
        BinanceFuturesUsdSymbol {
            symbol: Ustr::from("BTCUSDT"),
            pair: Ustr::from("BTCUSDT"),
            contract_type: "PERPETUAL".to_string(),
            delivery_date: 4_133_404_800_000,
            onboard_date: 1_569_398_400_000,
            status: BinanceTradingStatus::Trading,
            maint_margin_percent: "2.5000".to_string(),
            required_margin_percent: "5.0000".to_string(),
            base_asset: Ustr::from("BTC"),
            quote_asset: Ustr::from("USDT"),
            margin_asset: Ustr::from("USDT"),
            price_precision: 2,
            quantity_precision: 3,
            base_asset_precision: 8,
            quote_precision: 8,
            underlying_type: Some("COIN".to_string()),
            underlying_sub_type: vec!["PoW".to_string()],
            settle_plan: None,
            trigger_protect: Some("0.0500".to_string()),
            liquidation_fee: Some("0.012500".to_string()),
            market_take_bound: Some("0.05".to_string()),
            order_types: vec!["LIMIT".to_string(), "MARKET".to_string()],
            time_in_force: vec!["GTC".to_string(), "IOC".to_string()],
            filters: vec![
                json!({
                    "filterType": "PRICE_FILTER",
                    "tickSize": "0.10",
                    "maxPrice": "4529764",
                    "minPrice": "556.80"
                }),
                json!({
                    "filterType": "LOT_SIZE",
                    "stepSize": "0.001",
                    "maxQty": "1000",
                    "minQty": "0.001"
                }),
                json!({
                    "filterType": "MIN_NOTIONAL",
                    "notional": "5"
                }),
            ],
        }
    }

    fn sample_tradifi_usdm_symbol(
        symbol: &str,
        underlying: &str,
        underlying_type: Option<&str>,
    ) -> BinanceFuturesUsdSymbol {
        let mut definition = sample_usdm_symbol();
        definition.symbol = Ustr::from(symbol);
        definition.pair = Ustr::from(symbol);
        definition.contract_type = CONTRACT_TYPE_TRADIFI_PERPETUAL.to_string();
        definition.base_asset = Ustr::from(underlying);
        definition.underlying_type = underlying_type.map(str::to_string);
        definition
    }

    fn sample_coinm_symbol() -> BinanceFuturesCoinSymbol {
        BinanceFuturesCoinSymbol {
            symbol: Ustr::from("BTCUSD_PERP"),
            pair: Ustr::from("BTCUSD"),
            contract_type: "PERPETUAL".to_string(),
            delivery_date: 4_133_404_800_000,
            onboard_date: 1_569_398_400_000,
            contract_status: Some(BinanceContractStatus::Trading),
            contract_size: 100,
            maint_margin_percent: "2.5000".to_string(),
            required_margin_percent: "5.0000".to_string(),
            base_asset: Ustr::from("BTC"),
            quote_asset: Ustr::from("USD"),
            margin_asset: Ustr::from("BTC"),
            price_precision: 1,
            quantity_precision: 0,
            base_asset_precision: 8,
            quote_precision: 8,
            equal_qty_precision: None,
            trigger_protect: Some("0.0500".to_string()),
            liquidation_fee: Some("0.012500".to_string()),
            market_take_bound: Some("0.05".to_string()),
            order_types: vec!["LIMIT".to_string(), "MARKET".to_string()],
            time_in_force: vec!["GTC".to_string(), "IOC".to_string()],
            filters: vec![
                json!({
                    "filterType": "PRICE_FILTER",
                    "tickSize": "0.10",
                    "maxPrice": "1000000",
                    "minPrice": "0.10"
                }),
                json!({
                    "filterType": "LOT_SIZE",
                    "stepSize": "1",
                    "maxQty": "1000",
                    "minQty": "1"
                }),
                json!({
                    "filterType": "MIN_NOTIONAL",
                    "notional": "1"
                }),
            ],
        }
    }

    fn sample_spot_symbol_sbe() -> BinanceSymbolSbe {
        BinanceSymbolSbe {
            symbol: "ETHUSDT".to_string(),
            base_asset: "ETH".to_string(),
            quote_asset: "USDT".to_string(),
            base_asset_precision: 8,
            quote_asset_precision: 8,
            status: SBE_STATUS_TRADING,
            order_types: 0,
            iceberg_allowed: true,
            oco_allowed: true,
            oto_allowed: false,
            quote_order_qty_market_allowed: true,
            allow_trailing_stop: true,
            cancel_replace_allowed: true,
            amend_allowed: true,
            is_spot_trading_allowed: true,
            is_margin_trading_allowed: false,
            filters: crate::spot::http::models::BinanceSymbolFiltersSbe {
                notional_filters: Vec::new(),
                price_filter: Some(BinancePriceFilterSbe {
                    price_exponent: -8,
                    min_price: 1_000_000,
                    max_price: 100_000_000_000_000,
                    tick_size: 1_000_000,
                }),
                lot_size_filter: Some(BinanceLotSizeFilterSbe {
                    qty_exponent: -8,
                    min_qty: 10_000,
                    max_qty: 900_000_000_000,
                    step_size: 10_000,
                }),
            },
            permissions: vec![vec!["SPOT".to_string()]],
        }
    }

    #[rstest]
    #[case::absent(None, None)]
    #[case::blank(Some(" "), None)]
    #[case::zero(Some("0"), None)]
    #[case::negative(Some("-1.25"), None)]
    #[case::positive(Some("12.5e-1"), Some(dec!(1.25)))]
    fn test_parse_futures_min_notional(#[case] raw: Option<&str>, #[case] amount: Option<Decimal>) {
        let filters = raw.map_or_else(Vec::new, |value| {
            vec![json!({"filterType": "MIN_NOTIONAL", "notional": value})]
        });

        let currency = Currency::USD();
        let parsed = parse_futures_min_notional(&filters, currency).unwrap();

        assert_eq!(
            parsed.map(|notional| (notional.as_decimal(), notional.currency)),
            amount.map(|amount| (amount, currency))
        );
    }

    #[rstest]
    #[case::min(
        include_bytes!("../../test_data/spot/http_sbe/notional_min.sbe").as_slice(),
        include_str!("../../test_data/spot/http_json/notional_min.json"),
        dec!(12.34567891), None,
    )]
    #[case::range(
        include_bytes!("../../test_data/spot/http_sbe/notional_range.sbe").as_slice(),
        include_str!("../../test_data/spot/http_json/notional_range.json"),
        dec!(23.45678912), Some(dec!(98.76543219)),
    )]
    #[case::both(
        include_bytes!("../../test_data/spot/http_sbe/notional_both.sbe").as_slice(),
        include_str!("../../test_data/spot/http_json/notional_both.json"),
        dec!(23.45678912), Some(dec!(98.76543219)),
    )]
    fn test_spot_notional_fixtures(
        #[case] wire: &[u8],
        #[case] json: &str,
        #[case] minimum: Decimal,
        #[case] maximum: Option<Decimal>,
    ) {
        let decoded = crate::spot::http::parse::decode_exchange_info(wire).unwrap();
        let symbol: BinanceSymbolJson = serde_json::from_str(json).unwrap();
        let ts_event = UnixNanos::from(123_u64);
        let ts_init = UnixNanos::from(456_u64);
        let sbe =
            parse_spot_instrument_sbe_with_fees(&decoded.symbols[0], ts_event, ts_init).unwrap();
        let json = parse_spot_instrument_json_with_fees(&symbol, ts_event, ts_init).unwrap();
        let InstrumentAny::CurrencyPair(mut expected) =
            parse_spot_instrument_sbe_with_fees(&sample_spot_symbol_sbe(), ts_event, ts_init)
                .unwrap()
        else {
            panic!("Expected CurrencyPair")
        };
        let rules = decoded.symbols[0].filters.notional_filters.clone();
        expected.min_notional =
            Some(Money::from_decimal(minimum, expected.quote_currency).unwrap());
        expected.max_notional =
            maximum.map(|value| Money::from_decimal(value, expected.quote_currency).unwrap());
        let expected = serde_json::to_value(InstrumentAny::CurrencyPair(expected)).unwrap();

        assert_eq!(serde_json::to_value(sbe).unwrap(), expected);
        assert_eq!(serde_json::to_value(json).unwrap(), expected);
        assert_eq!(
            rules[0].min,
            if rules.len() == 2 || maximum.is_none() {
                dec!(12.34567891)
            } else {
                minimum
            }
        );

        for rule in &rules {
            if rule.max.is_none() {
                assert_eq!(
                    rule,
                    &BinanceNotionalFilter {
                        min: dec!(12.34567891),
                        max: None,
                        apply_min_to_market: true,
                        apply_max_to_market: false,
                        avg_price_mins: 7
                    }
                );
            } else {
                assert_eq!(
                    rule,
                    &BinanceNotionalFilter {
                        min: dec!(23.45678912),
                        max: Some(dec!(98.76543219)),
                        apply_min_to_market: false,
                        apply_max_to_market: true,
                        avg_price_mins: 3
                    }
                );
            }
        }
    }

    #[rstest]
    #[case("minNotional", "missing minNotional")]
    #[case("maxNotional", "missing maxNotional")]
    #[case("applyMinToMarket", "missing minimum notional market flag")]
    #[case("applyMaxToMarket", "missing applyMaxToMarket")]
    #[case("avgPriceMins", "missing avgPriceMins")]
    fn test_spot_notional_json_missing_fields(#[case] field: &str, #[case] error: &str) {
        let mut value: Value = serde_json::from_str(include_str!(
            "../../test_data/spot/http_json/notional_range.json"
        ))
        .unwrap();
        value["filters"][2].as_object_mut().unwrap().remove(field);
        let symbol = serde_json::from_value(value).unwrap();
        let result = parse_spot_instrument_json_with_fees(
            &symbol,
            UnixNanos::default(),
            UnixNanos::default(),
        );
        assert_eq!(result.unwrap_err().to_string(), error);
    }

    #[rstest]
    #[case(vec![(dec!(-1), None)], "negative minimum notional")]
    #[case(vec![(dec!(2), Some(dec!(1)))], "maximum notional is below minimum")]
    #[case(vec![(dec!(2), None), (dec!(0), Some(dec!(1)))], "conflicting notional bounds")]
    fn test_spot_notional_invalid_bounds(
        #[case] bounds: Vec<(Decimal, Option<Decimal>)>,
        #[case] error: &str,
    ) {
        let rules = bounds
            .into_iter()
            .map(|(min, max)| BinanceNotionalFilter {
                min,
                max,
                apply_min_to_market: false,
                apply_max_to_market: true,
                avg_price_mins: 7,
            })
            .collect::<Vec<_>>();

        let result = parse_spot_notional_rules(&rules, Currency::USD());

        assert_eq!(result.unwrap_err().to_string(), error);
    }

    fn sample_spot_instrument() -> InstrumentAny {
        let ts = UnixNanos::from(1_700_000_000_000_000_000_u64);
        parse_spot_instrument_sbe(&sample_spot_symbol_sbe(), ts, ts).unwrap()
    }

    fn sample_account_id() -> AccountId {
        AccountId::from("BINANCE-SPOT-001")
    }

    #[rstest]
    #[case::usdm_perpetual(BinanceProductType::UsdM, CONTRACT_TYPE_PERPETUAL)]
    #[case::usdm_delivery(BinanceProductType::UsdM, CONTRACT_TYPE_CURRENT_QUARTER)]
    #[case::usdm_tradfi(BinanceProductType::UsdM, CONTRACT_TYPE_TRADIFI_PERPETUAL)]
    #[case::coinm_perpetual(BinanceProductType::CoinM, CONTRACT_TYPE_PERPETUAL)]
    #[case::coinm_delivery(BinanceProductType::CoinM, CONTRACT_TYPE_CURRENT_QUARTER)]
    fn test_futures_initial_margin_factor(
        #[case] product: BinanceProductType,
        #[case] contract_type: &str,
    ) {
        let ts = UnixNanos::default();

        let instrument = if product == BinanceProductType::UsdM {
            let mut symbol = if contract_type == CONTRACT_TYPE_TRADIFI_PERPETUAL {
                sample_tradifi_usdm_symbol("XAUUSDT", "XAU", Some("COMMODITY"))
            } else {
                sample_usdm_symbol()
            };

            symbol.contract_type = contract_type.to_string();
            parse_usdm_instrument(&symbol, ts, ts).unwrap()
        } else {
            let mut symbol = sample_coinm_symbol();
            symbol.contract_type = contract_type.to_string();
            parse_coinm_instrument(&symbol, ts, ts).unwrap()
        };

        assert_eq!(instrument.margin_init(), Decimal::ONE);
        assert_eq!(instrument.margin_maint(), dec!(0.1));
    }

    #[rstest]
    fn test_parse_usdm_perpetual() {
        let symbol = sample_usdm_symbol();
        let ts = UnixNanos::from(1_700_000_000_000_000_000_u64);

        let result = parse_usdm_instrument(&symbol, ts, ts);
        assert!(result.is_ok(), "Failed: {:?}", result.err());

        let instrument = result.unwrap();
        match instrument {
            InstrumentAny::CryptoPerpetual(perp) => {
                assert_eq!(perp.id.to_string(), "BTCUSDT-PERP.BINANCE");
                assert_eq!(perp.raw_symbol.to_string(), "BTCUSDT");
                assert_eq!(perp.base_currency.code, "BTC");
                assert_eq!(perp.quote_currency.code, "USDT");
                assert_eq!(perp.settlement_currency.code, "USDT");
                assert!(!perp.is_inverse);
                assert_eq!(perp.price_increment, Price::from_str("0.10").unwrap());
                assert_eq!(perp.size_increment, Quantity::from_str("0.001").unwrap());
                assert_eq!(
                    perp.min_notional,
                    Some(Money::new(5.0, perp.quote_currency)),
                );
            }
            other => panic!("Expected CryptoPerpetual, was {other:?}"),
        }
    }

    #[rstest]
    #[case::equity("SNDKUSDT", "SNDK", "EQUITY", AssetClass::Equity)]
    #[case::chinese_equity("UNITREEUSDT", "UNITREE", "CN_EQUITY", AssetClass::Equity)]
    #[case::korean_equity("005930USDT", "005930", "KR_EQUITY", AssetClass::Equity)]
    #[case::hong_kong_equity("0700USDT", "0700", "HK_EQUITY", AssetClass::Equity)]
    #[case::premarket("SPCXUSDT", "SPCX", "PREMARKET", AssetClass::Equity)]
    #[case::commodity("XAUUSDT", "XAU", "COMMODITY", AssetClass::Commodity)]
    #[case::fx("USDBRLUSDT", "USDBRL", "FX", AssetClass::FX)]
    fn test_parse_usdm_tradifi_perpetual(
        #[case] raw_symbol: &str,
        #[case] underlying: &str,
        #[case] underlying_type: &str,
        #[case] expected_asset_class: AssetClass,
    ) {
        let symbol = sample_tradifi_usdm_symbol(raw_symbol, underlying, Some(underlying_type));
        let ts = UnixNanos::from(1_700_000_000_000_000_000_u64);

        let instrument = parse_usdm_instrument(&symbol, ts, ts).unwrap();
        match instrument {
            InstrumentAny::PerpetualContract(perp) => {
                assert_eq!(perp.id.to_string(), format!("{raw_symbol}-PERP.BINANCE"));
                assert_eq!(perp.raw_symbol.to_string(), raw_symbol);
                assert_eq!(perp.underlying, Ustr::from(underlying));
                assert_eq!(perp.asset_class, expected_asset_class);
                assert_eq!(perp.base_currency, None);
                assert_eq!(perp.quote_currency.code, "USDT");
                assert_eq!(perp.settlement_currency.code, "USDT");
                assert!(!perp.is_inverse);
                assert_eq!(perp.price_increment, Price::from_str("0.10").unwrap());
                assert_eq!(perp.size_increment, Quantity::from_str("0.001").unwrap());
                assert_eq!(
                    perp.min_notional,
                    Some(Money::new(5.0, perp.quote_currency)),
                );
            }
            other => panic!("Expected PerpetualContract, was {other:?}"),
        }
    }

    #[rstest]
    #[case::missing(
        None,
        "Missing underlying type for TRADIFI_PERPETUAL symbol 'SNDKUSDT'"
    )]
    #[case::unknown(
        Some("INDEX"),
        "Unsupported underlying type 'INDEX' for TRADIFI_PERPETUAL symbol 'SNDKUSDT'"
    )]
    fn test_parse_usdm_tradifi_perpetual_rejects_invalid_underlying_type(
        #[case] underlying_type: Option<&str>,
        #[case] expected_error: &str,
    ) {
        let symbol = sample_tradifi_usdm_symbol("SNDKUSDT", "SNDK", underlying_type);
        let ts = UnixNanos::from(1_700_000_000_000_000_000_u64);

        let error = parse_usdm_instrument(&symbol, ts, ts).unwrap_err();
        assert_eq!(error.to_string(), expected_error);
    }

    #[rstest]
    #[case::current_week(CONTRACT_TYPE_CURRENT_WEEK)]
    #[case::next_week(CONTRACT_TYPE_NEXT_WEEK)]
    #[case::current_month(CONTRACT_TYPE_CURRENT_MONTH)]
    #[case::next_month(CONTRACT_TYPE_NEXT_MONTH)]
    #[case::current_quarter(CONTRACT_TYPE_CURRENT_QUARTER)]
    #[case::next_quarter(CONTRACT_TYPE_NEXT_QUARTER)]
    fn test_parse_usdm_delivery(#[case] contract_type: &str) {
        let mut symbol = sample_usdm_symbol();
        symbol.symbol = Ustr::from("BTCUSDT_260925");
        symbol.contract_type = contract_type.to_string();
        symbol.onboard_date = 1_774_598_400_000;
        symbol.delivery_date = 1_790_323_200_000;
        let ts = UnixNanos::from(1_700_000_000_000_000_000_u64);

        let result = parse_usdm_instrument(&symbol, ts, ts).unwrap();
        let InstrumentAny::CryptoFuture(future) = result else {
            panic!("Expected CryptoFuture, was {result:?}");
        };

        assert_eq!(future.id.to_string(), "BTCUSDT_260925.BINANCE");
        assert_eq!(future.raw_symbol.to_string(), "BTCUSDT_260925");
        assert_eq!(future.underlying.code, "BTC");
        assert_eq!(future.quote_currency.code, "USDT");
        assert_eq!(future.settlement_currency.code, "USDT");
        assert!(!future.is_inverse);
        assert_eq!(
            future.activation_ns,
            UnixNanos::from_millis(1_774_598_400_000)
        );
        assert_eq!(
            future.expiration_ns,
            UnixNanos::from_millis(1_790_323_200_000)
        );
        assert_eq!(future.price_increment, Price::from_str("0.10").unwrap());
        assert_eq!(future.size_increment, Quantity::from_str("0.001").unwrap());
        assert_eq!(future.multiplier, Quantity::from(1));
        assert_eq!(
            future.max_quantity,
            Some(Quantity::from_str("1000").unwrap())
        );
        assert_eq!(
            future.min_quantity,
            Some(Quantity::from_str("0.001").unwrap())
        );
        assert_eq!(
            future.min_notional,
            Some(Money::new(5.0, future.quote_currency)),
        );
        assert_eq!(future.max_price, Some(Price::from_str("4529764").unwrap()));
        assert_eq!(future.min_price, Some(Price::from_str("556.80").unwrap()));
    }

    #[rstest]
    fn test_parse_usdm_unsupported_contract_type_fails() {
        let mut symbol = sample_usdm_symbol();
        symbol.contract_type = "UNKNOWN".to_string();
        let ts = UnixNanos::from(1_700_000_000_000_000_000_u64);

        let error = parse_usdm_instrument(&symbol, ts, ts).unwrap_err();

        assert!(
            error
                .to_string()
                .contains("Unsupported USD-M contract type")
        );
    }

    #[rstest]
    fn test_parse_missing_price_filter_fails() {
        let mut symbol = sample_usdm_symbol();
        symbol.filters = vec![json!({
            "filterType": "LOT_SIZE",
            "stepSize": "0.001",
            "maxQty": "1000",
            "minQty": "0.001"
        })];
        let ts = UnixNanos::from(1_700_000_000_000_000_000_u64);

        let result = parse_usdm_instrument(&symbol, ts, ts);
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("Missing PRICE_FILTER")
        );
    }

    #[rstest]
    fn test_parse_coinm_perpetual() {
        let symbol = sample_coinm_symbol();
        let ts = UnixNanos::from(1_700_000_000_000_000_000_u64);

        let result = parse_coinm_instrument(&symbol, ts, ts).unwrap();

        match result {
            InstrumentAny::CryptoPerpetual(perp) => {
                assert_eq!(perp.id.to_string(), "BTCUSD_PERP.BINANCE");
                assert_eq!(perp.raw_symbol.to_string(), "BTCUSD_PERP");
                assert_eq!(perp.base_currency.code, "BTC");
                assert_eq!(perp.quote_currency.code, "USD");
                assert_eq!(perp.settlement_currency.code, "BTC");
                assert!(perp.is_inverse);
                assert_eq!(perp.price_increment, Price::from_str("0.10").unwrap());
                assert_eq!(perp.size_increment, Quantity::from_str("1").unwrap());
                assert_eq!(
                    perp.min_notional,
                    Some(Money::new(1.0, perp.quote_currency)),
                );
            }
            other => panic!("Expected CryptoPerpetual, was {other:?}"),
        }
    }

    #[rstest]
    #[case::current_quarter(CONTRACT_TYPE_CURRENT_QUARTER)]
    #[case::next_quarter(CONTRACT_TYPE_NEXT_QUARTER)]
    fn test_parse_coinm_delivery(#[case] contract_type: &str) {
        let mut symbol = sample_coinm_symbol();
        symbol.symbol = Ustr::from("BTCUSD_260925");
        symbol.contract_type = contract_type.to_string();
        symbol.onboard_date = 1_774_598_400_000;
        symbol.delivery_date = 1_790_323_200_000;
        let ts = UnixNanos::from(1_700_000_000_000_000_000_u64);

        let result = parse_coinm_instrument(&symbol, ts, ts).unwrap();
        let InstrumentAny::CryptoFuture(future) = result else {
            panic!("Expected CryptoFuture, was {result:?}");
        };

        assert_eq!(future.id.to_string(), "BTCUSD_260925.BINANCE");
        assert_eq!(future.raw_symbol.to_string(), "BTCUSD_260925");
        assert_eq!(future.underlying.code, "BTC");
        assert_eq!(future.quote_currency.code, "USD");
        assert_eq!(future.settlement_currency.code, "BTC");
        assert!(future.is_inverse);
        assert_eq!(
            future.activation_ns,
            UnixNanos::from_millis(1_774_598_400_000)
        );
        assert_eq!(
            future.expiration_ns,
            UnixNanos::from_millis(1_790_323_200_000)
        );
        assert_eq!(future.price_increment, Price::from_str("0.10").unwrap());
        assert_eq!(future.size_increment, Quantity::from_str("1").unwrap());
        assert_eq!(future.multiplier, Quantity::from(100));
        assert_eq!(
            future.max_quantity,
            Some(Quantity::from_str("1000").unwrap())
        );
        assert_eq!(future.min_quantity, Some(Quantity::from_str("1").unwrap()));
        assert_eq!(future.max_price, Some(Price::from_str("1000000").unwrap()));
        assert_eq!(future.min_price, Some(Price::from_str("0.10").unwrap()));
    }

    #[rstest]
    fn test_parse_coinm_month_contract_fails() {
        let mut symbol = sample_coinm_symbol();
        symbol.contract_type = CONTRACT_TYPE_CURRENT_MONTH.to_string();
        let ts = UnixNanos::from(1_700_000_000_000_000_000_u64);

        let error = parse_coinm_instrument(&symbol, ts, ts).unwrap_err();

        assert!(
            error
                .to_string()
                .contains("Unsupported COIN-M contract type")
        );
    }

    #[rstest]
    fn test_parse_spot_instrument_sbe() {
        let symbol = sample_spot_symbol_sbe();
        let ts = UnixNanos::from(1_700_000_000_000_000_000_u64);

        let result = parse_spot_instrument_sbe(&symbol, ts, ts).unwrap();

        match result {
            InstrumentAny::CurrencyPair(pair) => {
                assert_eq!(pair.id.to_string(), "ETHUSDT.BINANCE");
                assert_eq!(pair.raw_symbol.to_string(), "ETHUSDT");
                assert_eq!(pair.base_currency.code, "ETH");
                assert_eq!(pair.quote_currency.code, "USDT");
                assert_eq!(pair.price_increment, Price::from_str("0.01").unwrap());
                assert_eq!(pair.size_increment, Quantity::from_str("0.0001").unwrap());
            }
            other => panic!("Expected CurrencyPair, was {other:?}"),
        }
    }

    #[rstest]
    #[case::finer_than_tick(8, dec!(0.01), 8, dec!(1234.57))]
    #[case::equal_to_tick(2, dec!(0.01), 2, dec!(1234.57))]
    #[case::coarser_than_tick(0, dec!(0.01), 2, dec!(1234.57))]
    #[case::whole_number_tick(8, dec!(1), 0, dec!(1235))]
    fn test_spot_price_precision_keeps_make_price_on_tick(
        #[case] quote_asset_precision: u8,
        #[case] tick_size: Decimal,
        #[case] expected_precision: u8,
        #[case] expected_price: Decimal,
    ) {
        let mut symbol_sbe = sample_spot_symbol_sbe();
        symbol_sbe.quote_asset_precision = quote_asset_precision;
        symbol_sbe.filters.price_filter.as_mut().unwrap().tick_size =
            (tick_size * dec!(100000000)).try_into().unwrap();
        let mut symbol_json: BinanceSymbolJson = serde_json::from_str(include_str!(
            "../../test_data/spot/http_json/notional_min.json"
        ))
        .unwrap();
        symbol_json.quote_asset_precision = quote_asset_precision;
        symbol_json.filters[0].tick_size = Some(format!("{tick_size:.8}"));
        let ts = UnixNanos::from(1_700_000_000_000_000_000_u64);

        let instruments = [
            parse_spot_instrument_sbe(&symbol_sbe, ts, ts).unwrap(),
            parse_spot_instrument_json_with_fees(&symbol_json, ts, ts).unwrap(),
        ];

        for instrument in instruments {
            assert_eq!(instrument.price_precision(), expected_precision);
            assert_eq!(instrument.price_increment().precision, expected_precision);
            assert_eq!(instrument.price_increment().as_decimal(), tick_size);
            assert_eq!(instrument.make_price(1234.567).as_decimal(), expected_price);
        }
    }

    #[rstest]
    #[case::price_precision("1234.50000000", "1234.50")]
    #[case::tick_precision("1234.50", "1234.50")]
    #[case::fewer_decimals("1234.5", "1234.5")]
    #[case::off_tick("1234.56700000", "1234.567")]
    fn test_format_spot_order_price(#[case] price: &str, #[case] expected: &str) {
        let ts = UnixNanos::from(1_700_000_000_000_000_000_u64);
        let instrument = parse_spot_instrument_sbe(&sample_spot_symbol_sbe(), ts, ts).unwrap();

        assert_eq!(
            format_spot_order_price(Price::from(price), &instrument),
            expected
        );
    }

    #[rstest]
    fn test_not_trading_parse_errors_stay_debug_for_bulk_loads() {
        let mut symbol = sample_spot_symbol_sbe();
        symbol.status = 3;
        let ts = UnixNanos::from(1_700_000_000_000_000_000_u64);
        let error = parse_spot_instrument_sbe(&symbol, ts, ts).unwrap_err();

        assert!(is_not_trading_error(&error));
        assert!(!should_warn_on_instrument_parse_error(true, false, &error));
        assert!(should_warn_on_instrument_parse_error(true, true, &error));
    }

    #[rstest]
    #[case::delivering(BinanceTradingStatus::Delivering, "CURRENT_QUARTER DELIVERING", None)]
    #[case::pending_tradifi(
        BinanceTradingStatus::PendingTrading,
        "TRADIFI_PERPETUAL",
        Some("COIN")
    )]
    fn test_usdm_non_trading_skips_warn_only_for_explicit_symbols(
        #[case] status: BinanceTradingStatus,
        #[case] contract_type: &str,
        #[case] underlying_type: Option<&str>,
    ) {
        let mut symbol = sample_usdm_symbol();
        symbol.status = status;
        symbol.contract_type = contract_type.to_string();
        symbol.underlying_type = underlying_type.map(str::to_string);
        let ts = UnixNanos::from(1_700_000_000_000_000_000_u64);

        let error = parse_usdm_instrument(&symbol, ts, ts).unwrap_err();

        assert!(
            !should_warn_on_instrument_parse_error(true, false, &error),
            "Unexpected warning in bulk load: {error}"
        );
        assert!(should_warn_on_instrument_parse_error(true, true, &error));
    }

    #[rstest]
    fn test_all_producers_emit_detectable_not_trading_errors() {
        let ts = UnixNanos::from(1_700_000_000_000_000_000_u64);

        let mut sbe = sample_spot_symbol_sbe();
        sbe.status = 3;
        let sbe_err = parse_spot_instrument_sbe(&sbe, ts, ts).unwrap_err();

        let json = BinanceSymbolJson {
            symbol: "ETHUSDT".to_string(),
            status: "BREAK".to_string(),
            base_asset: "ETH".to_string(),
            quote_asset: "USDT".to_string(),
            base_asset_precision: 8,
            quote_asset_precision: 8,
            filters: Vec::new(),
        };
        let json_err = parse_spot_instrument_json_with_fees(&json, ts, ts).unwrap_err();

        let mut usdm = sample_usdm_symbol();
        usdm.status = BinanceTradingStatus::Halt;
        let usdm_err = parse_usdm_instrument(&usdm, ts, ts).unwrap_err();

        let mut coinm = sample_coinm_symbol();
        coinm.contract_status = Some(BinanceContractStatus::Delivering);
        coinm.contract_type = "CURRENT_QUARTER DELIVERING".to_string();
        let coinm_err = parse_coinm_instrument(&coinm, ts, ts).unwrap_err();

        for error in [&sbe_err, &json_err, &usdm_err, &coinm_err] {
            assert!(is_not_trading_error(error), "undetected: {error}");
        }
    }

    #[rstest]
    fn test_unexpected_parse_errors_honor_log_warnings() {
        let error = anyhow::anyhow!("Missing PRICE_FILTER in symbol filters");

        assert!(!is_not_trading_error(&error));
        assert!(should_warn_on_instrument_parse_error(true, false, &error));
        assert!(!should_warn_on_instrument_parse_error(false, true, &error));
    }

    #[rstest]
    fn test_parse_spot_trades_sbe() {
        let instrument = sample_spot_instrument();
        let trades = BinanceTrades {
            price_exponent: -2,
            qty_exponent: -4,
            trades: vec![
                crate::spot::http::models::BinanceTrade {
                    id: 1,
                    price_mantissa: 12_345,
                    qty_mantissa: 25_000,
                    quote_qty_mantissa: 0,
                    time: 1_700_000_000_000_000,
                    is_buyer_maker: false,
                    is_best_match: true,
                },
                crate::spot::http::models::BinanceTrade {
                    id: 2,
                    price_mantissa: 12_340,
                    qty_mantissa: 10_000,
                    quote_qty_mantissa: 0,
                    time: 1_700_000_000_500_000,
                    is_buyer_maker: true,
                    is_best_match: true,
                },
            ],
        };

        let ts_init = UnixNanos::from(1_700_000_001_000_000_000_u64);

        let result = parse_spot_trades_sbe(&trades, &instrument, ts_init).unwrap();

        assert_eq!(result.len(), 2);
        assert_eq!(result[0].instrument_id, instrument.id());
        assert_eq!(result[0].price.as_f64(), 123.45);
        assert_eq!(result[0].size.as_f64(), 2.5);
        assert_eq!(result[0].aggressor_side, AggressorSide::Buy);
        assert_eq!(result[0].trade_id, TradeId::new("1"));
        assert_eq!(
            result[0].ts_event,
            UnixNanos::from(1_700_000_000_000_000_000_u64)
        );
        assert_eq!(result[0].ts_init, ts_init);
        assert_eq!(result[1].aggressor_side, AggressorSide::Sell);
    }

    #[rstest]
    #[case(SbeOrderType::LimitMaker, OrderType::Limit, None)]
    #[case(SbeOrderType::TakeProfit, OrderType::MarketIfTouched, Some(12_000))]
    #[case(SbeOrderType::TakeProfitLimit, OrderType::LimitIfTouched, Some(12_000))]
    #[case(SbeOrderType::StopLoss, OrderType::StopMarket, Some(12_000))]
    #[case(SbeOrderType::StopLossLimit, OrderType::StopLimit, Some(12_000))]
    fn test_parse_order_status_report_sbe(
        #[case] order_type: SbeOrderType,
        #[case] expected: OrderType,
        #[case] stop_price_mantissa: Option<i64>,
    ) {
        let instrument = sample_spot_instrument();
        let order = BinanceOrderResponse {
            price_exponent: -2,
            qty_exponent: -4,
            order_id: 42,
            order_list_id: Some(77),
            price_mantissa: 12_345,
            orig_qty_mantissa: 25_000,
            executed_qty_mantissa: 10_000,
            cummulative_quote_qty_mantissa: 123_450_000,
            status: SbeOrderStatus::PartiallyFilled,
            time_in_force: SbeTimeInForce::Gtc,
            order_type,
            side: SbeOrderSide::Buy,
            stop_price_mantissa,
            iceberg_qty_mantissa: None,
            time: 1_700_000_000_000_000,
            update_time: 1_700_000_000_100_000,
            is_working: true,
            working_time: Some(1_700_000_000_050_000),
            orig_quote_order_qty_mantissa: 0,
            self_trade_prevention_mode:
                crate::spot::sbe::spot::self_trade_prevention_mode::SelfTradePreventionMode::None,
            client_order_id: "client-123".to_string(),
            symbol: "ETHUSDT".to_string(),
            expiry_reason: None,
        };

        let ts_init = UnixNanos::from(1_700_000_001_000_000_000_u64);

        let report = parse_order_status_report_sbe(
            &order,
            sample_account_id(),
            &instrument,
            BINANCE_NAUTILUS_SPOT_BROKER_ID,
            ts_init,
        )
        .unwrap();

        assert_eq!(report.account_id, sample_account_id());
        assert_eq!(report.instrument_id, instrument.id());
        assert_eq!(
            report.client_order_id,
            Some(ClientOrderId::new("client-123"))
        );
        assert_eq!(report.venue_order_id, VenueOrderId::new("42"));
        assert_eq!(report.order_side, OrderSide::Buy.into());
        assert_eq!(report.order_type, expected);
        assert_eq!(report.order_status, OrderStatus::PartiallyFilled);
        assert_eq!(report.quantity.as_f64(), 2.5);
        assert_eq!(report.filled_qty.as_f64(), 1.0);
        assert_eq!(report.order_list_id, Some(OrderListId::new("77")));
        assert_eq!(report.price, Some(Price::new(123.45, 2)));
        assert_eq!(report.avg_px.unwrap().to_string(), "123.45000000");
        assert_eq!(report.post_only, order_type == SbeOrderType::LimitMaker);
        assert_eq!(
            report.trigger_price,
            stop_price_mantissa.map(|_| Price::from("120.00"))
        );
        assert_eq!(
            report.trigger_type,
            stop_price_mantissa.map(|_| TriggerType::LastPrice)
        );
        assert_eq!(
            report.ts_accepted,
            UnixNanos::from(1_700_000_000_000_000_000_u64)
        );
        assert_eq!(
            report.ts_last,
            UnixNanos::from(1_700_000_000_100_000_000_u64)
        );
        assert_eq!(report.ts_init, ts_init);
    }

    #[rstest]
    #[case(SbeOrderType::TakeProfit, OrderType::MarketIfTouched)]
    #[case(SbeOrderType::TakeProfitLimit, OrderType::LimitIfTouched)]
    #[case(SbeOrderType::StopLoss, OrderType::StopMarket)]
    #[case(SbeOrderType::StopLossLimit, OrderType::StopLimit)]
    fn test_parse_new_order_response_sbe(
        #[case] order_type: SbeOrderType,
        #[case] expected: OrderType,
    ) {
        let instrument = sample_spot_instrument();
        let response = BinanceNewOrderResponse {
            price_exponent: -2,
            qty_exponent: -4,
            order_id: 99,
            order_list_id: Some(7),
            transact_time: 1_700_000_000_000_000,
            price_mantissa: 12_100,
            orig_qty_mantissa: 20_000,
            executed_qty_mantissa: 5_000,
            cummulative_quote_qty_mantissa: 60_500_000,
            status: SbeOrderStatus::New,
            time_in_force: SbeTimeInForce::Gtc,
            order_type,
            side: SbeOrderSide::Sell,
            stop_price_mantissa: Some(12_000),
            working_time: Some(1_700_000_000_000_000),
            self_trade_prevention_mode:
                crate::spot::sbe::spot::self_trade_prevention_mode::SelfTradePreventionMode::None,
            client_order_id: "client-456".to_string(),
            symbol: "ETHUSDT".to_string(),
            fills: vec![],
            expiry_reason: None,
        };

        let ts_init = UnixNanos::from(1_700_000_001_000_000_000_u64);

        let report = parse_new_order_response_sbe(
            &response,
            sample_account_id(),
            &instrument,
            BINANCE_NAUTILUS_SPOT_BROKER_ID,
            ts_init,
        )
        .unwrap();

        assert_eq!(report.account_id, sample_account_id());
        assert_eq!(report.instrument_id, instrument.id());
        assert_eq!(
            report.client_order_id,
            Some(ClientOrderId::new("client-456"))
        );
        assert_eq!(report.venue_order_id, VenueOrderId::new("99"));
        assert_eq!(report.order_side, OrderSide::Sell.into());
        assert_eq!(report.order_type, expected);
        assert_eq!(report.order_status, OrderStatus::Accepted);
        assert_eq!(report.quantity.as_f64(), 2.0);
        assert_eq!(report.filled_qty.as_f64(), 0.5);
        assert_eq!(report.order_list_id, Some(OrderListId::new("7")));
        assert_eq!(report.price, Some(Price::new(121.0, 2)));
        assert_eq!(report.trigger_price, Some(Price::new(120.0, 2)));
        assert_eq!(report.trigger_type, Some(TriggerType::LastPrice));
        // `as_decimal()` carries the price precision, where the old `as_f64()` hop dropped it
        assert_eq!(report.avg_px, Some(dec!(121.00)));
        assert_eq!(report.avg_px.unwrap().to_string(), "121.00000000");
        assert!(!report.post_only);
        assert_eq!(
            report.ts_accepted,
            UnixNanos::from(1_700_000_000_000_000_000_u64)
        );
        assert_eq!(
            report.ts_last,
            UnixNanos::from(1_700_000_000_000_000_000_u64)
        );
    }

    #[rstest]
    fn test_parse_fill_report_sbe() {
        let instrument = sample_spot_instrument();
        let trade = BinanceAccountTrade {
            price_exponent: -2,
            qty_exponent: -4,
            commission_exponent: -8,
            id: 123,
            order_id: 456,
            order_list_id: None,
            price_mantissa: 12_345,
            qty_mantissa: 25_000,
            quote_qty_mantissa: 0,
            commission_mantissa: 10_000,
            time: 1_700_000_000_000_000,
            is_buyer: false,
            is_maker: true,
            is_best_match: true,
            symbol: "ETHUSDT".to_string(),
            commission_asset: "USDT".to_string(),
        };

        let ts_init = UnixNanos::from(1_700_000_001_000_000_000_u64);

        let report = parse_fill_report_sbe(
            &trade,
            sample_account_id(),
            &instrument,
            Currency::from("USDT"),
            ts_init,
        )
        .unwrap();

        assert_eq!(report.account_id, sample_account_id());
        assert_eq!(report.instrument_id, instrument.id());
        assert_eq!(report.venue_order_id, VenueOrderId::new("456"));
        assert_eq!(report.trade_id, TradeId::new("123"));
        assert_eq!(report.order_side, OrderSide::Sell);
        assert_eq!(report.last_qty.as_f64(), 2.5);
        assert_eq!(report.last_px.as_f64(), 123.45);
        assert_eq!(report.liquidity_side, LiquiditySide::Maker);
        assert_eq!(report.commission.as_f64(), 0.0001);
        assert_eq!(
            report.ts_event,
            UnixNanos::from(1_700_000_000_000_000_000_u64)
        );
        assert_eq!(report.ts_init, ts_init);
        assert!(report.client_order_id.is_none());
    }

    #[rstest]
    fn test_parse_klines_to_bars() {
        use nautilus_model::enums::{AggregationSource, PriceType};

        let instrument = sample_spot_instrument();
        let bar_type = BarType::new(
            instrument.id(),
            BarSpecification::new(1, BarAggregation::Minute, PriceType::Last),
            AggregationSource::External,
        );
        let klines = BinanceKlines {
            price_exponent: -2,
            qty_exponent: -4,
            klines: vec![crate::spot::http::models::BinanceKline {
                open_time: 1_700_000_000_000_000,
                open_price: 12_000,
                high_price: 12_500,
                low_price: 11_900,
                close_price: 12_345,
                volume: 1_234_500_i128.to_le_bytes(),
                close_time: 1_700_000_059_999_000,
                quote_volume: 777_788_i128.to_le_bytes(),
                num_trades: 100,
                taker_buy_base_volume: 56_789_i128.to_le_bytes(),
                taker_buy_quote_volume: 9_901_i128.to_le_bytes(),
            }],
        };

        let ts_init = UnixNanos::from(1_700_000_001_000_000_000_u64);

        let bars = parse_klines_to_binance_bars(&klines, bar_type, &instrument, ts_init).unwrap();

        assert_eq!(bars.len(), 1);
        assert_eq!(bars[0].bar_type, bar_type);
        assert_eq!(bars[0].open, Price::new(120.0, 2));
        assert_eq!(bars[0].high, Price::new(125.0, 2));
        assert_eq!(bars[0].low, Price::new(119.0, 2));
        assert_eq!(bars[0].close, Price::new(123.45, 2));
        assert_eq!(bars[0].volume, Quantity::new(123.45, 4));
        assert_eq!(bars[0].quote_volume, dec!(7777.88));
        assert_eq!(bars[0].count, 100);
        assert_eq!(bars[0].taker_buy_base_volume, dec!(5.6789));
        assert_eq!(bars[0].taker_buy_quote_volume, dec!(99.01));
        assert_eq!(
            bars[0].ts_event,
            UnixNanos::from(1_700_000_059_999_000_000_u64)
        );
        assert_eq!(bars[0].ts_init, ts_init);
    }

    mod bar_spec_tests {
        use std::num::NonZeroUsize;

        use nautilus_model::{
            data::BarSpecification,
            enums::{BarAggregation, PriceType},
        };

        use super::*;
        use crate::common::enums::BinanceKlineInterval;

        fn make_bar_spec(step: usize, aggregation: BarAggregation) -> BarSpecification {
            BarSpecification {
                step: NonZeroUsize::new(step).unwrap(),
                aggregation,
                price_type: PriceType::Last,
            }
        }

        #[rstest]
        #[case(1, BarAggregation::Second, BinanceKlineInterval::Second1)]
        #[case(1, BarAggregation::Minute, BinanceKlineInterval::Minute1)]
        #[case(3, BarAggregation::Minute, BinanceKlineInterval::Minute3)]
        #[case(5, BarAggregation::Minute, BinanceKlineInterval::Minute5)]
        #[case(15, BarAggregation::Minute, BinanceKlineInterval::Minute15)]
        #[case(30, BarAggregation::Minute, BinanceKlineInterval::Minute30)]
        #[case(1, BarAggregation::Hour, BinanceKlineInterval::Hour1)]
        #[case(2, BarAggregation::Hour, BinanceKlineInterval::Hour2)]
        #[case(4, BarAggregation::Hour, BinanceKlineInterval::Hour4)]
        #[case(6, BarAggregation::Hour, BinanceKlineInterval::Hour6)]
        #[case(8, BarAggregation::Hour, BinanceKlineInterval::Hour8)]
        #[case(12, BarAggregation::Hour, BinanceKlineInterval::Hour12)]
        #[case(1, BarAggregation::Day, BinanceKlineInterval::Day1)]
        #[case(3, BarAggregation::Day, BinanceKlineInterval::Day3)]
        #[case(1, BarAggregation::Week, BinanceKlineInterval::Week1)]
        #[case(1, BarAggregation::Month, BinanceKlineInterval::Month1)]
        fn test_bar_spec_to_binance_interval(
            #[case] step: usize,
            #[case] aggregation: BarAggregation,
            #[case] expected: BinanceKlineInterval,
        ) {
            let bar_spec = make_bar_spec(step, aggregation);
            let result = bar_spec_to_binance_interval(bar_spec).unwrap();
            assert_eq!(result, expected);
        }

        #[rstest]
        #[case(PriceType::Mark)]
        #[case(PriceType::Index)]
        fn test_binance_interval_rejects_reference_candles(#[case] price_type: PriceType) {
            let spec = BarSpecification::new(1, BarAggregation::Minute, price_type);
            let error = bar_spec_to_binance_interval(spec).unwrap_err();

            assert_eq!(
                error.to_string(),
                format!("Binance trade klines do not support {price_type} bars")
            );
        }

        #[rstest]
        fn test_unsupported_second_interval() {
            let bar_spec = make_bar_spec(2, BarAggregation::Second);
            let result = bar_spec_to_binance_interval(bar_spec);
            assert!(result.is_err());
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("Unsupported second interval")
            );
        }

        #[rstest]
        fn test_unsupported_minute_interval() {
            let bar_spec = make_bar_spec(7, BarAggregation::Minute);
            let result = bar_spec_to_binance_interval(bar_spec);
            assert!(result.is_err());
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("Unsupported minute interval")
            );
        }

        #[rstest]
        fn test_unsupported_aggregation() {
            let bar_spec = make_bar_spec(100, BarAggregation::Tick);
            let result = bar_spec_to_binance_interval(bar_spec);
            assert!(result.is_err());
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("Unsupported bar aggregation")
            );
        }
    }

    mod sbe_precision_tests {
        use super::*;
        use crate::spot::http::models::{BinanceLotSizeFilterSbe, BinancePriceFilterSbe};

        #[rstest]
        #[case::precision_0(100_000_000, -8, 0)]
        #[case::precision_1(10_000_000, -8, 1)]
        #[case::precision_2(1_000_000, -8, 2)]
        #[case::precision_3(100_000, -8, 3)]
        #[case::precision_4(10_000, -8, 4)]
        #[case::precision_5(1_000, -8, 5)]
        #[case::precision_6(100, -8, 6)]
        #[case::precision_7(10, -8, 7)]
        #[case::precision_8(1, -8, 8)]
        fn test_sbe_mantissa_precision(
            #[case] mantissa: i64,
            #[case] exponent: i8,
            #[case] expected: u8,
        ) {
            let result = sbe_mantissa_precision(mantissa, exponent);
            assert_eq!(
                result, expected,
                "mantissa={mantissa}, exponent={exponent}: expected {expected}, was {result}"
            );
        }

        #[rstest]
        fn test_sbe_mantissa_precision_zero_mantissa() {
            assert_eq!(sbe_mantissa_precision(0, -8), 0);
        }

        #[rstest]
        fn test_sbe_mantissa_precision_positive_exponent() {
            assert_eq!(sbe_mantissa_precision(1, 0), 0);
            assert_eq!(sbe_mantissa_precision(5, 2), 0);
        }

        #[rstest]
        fn test_parse_sbe_price_filter_ethusdc() {
            let filter = BinancePriceFilterSbe {
                price_exponent: -8,
                min_price: 1_000_000,
                max_price: 100_000_000_000_000,
                tick_size: 1_000_000,
            };

            let (tick_size, max_price, min_price) = parse_sbe_price_filter(&filter, 2).unwrap();
            let max_price = max_price.unwrap();
            let min_price = min_price.unwrap();

            assert_eq!(tick_size.precision, 2, "tick_size precision");
            assert_eq!(tick_size.as_decimal(), dec!(0.01));
            assert_eq!(max_price.precision, 2);
            assert_eq!(max_price.as_decimal(), dec!(1000000.00));
            assert_eq!(min_price.precision, 2);
            assert_eq!(min_price.as_decimal(), dec!(0.01));
        }

        #[rstest]
        fn test_parse_sbe_price_filter_shibusdt() {
            let filter = BinancePriceFilterSbe {
                price_exponent: -8,
                min_price: 1,
                max_price: 100_000_000,
                tick_size: 1,
            };

            let (tick_size, _, _) = parse_sbe_price_filter(&filter, 8).unwrap();

            assert_eq!(tick_size.precision, 8);
            assert_eq!(tick_size.as_decimal(), dec!(0.00000001));
        }

        #[rstest]
        fn test_parse_sbe_lot_size_filter_ethusdc() {
            let filter = BinanceLotSizeFilterSbe {
                qty_exponent: -8,
                min_qty: 10_000,
                max_qty: 900_000_000_000,
                step_size: 10_000,
            };

            let (step_size, max_qty, min_qty) = parse_sbe_lot_size_filter(&filter).unwrap();
            let max_qty = max_qty.unwrap();
            let min_qty = min_qty.unwrap();

            assert_eq!(step_size.precision, 4, "step_size precision");
            assert_eq!(step_size.as_decimal(), dec!(0.0001));
            assert_eq!(min_qty.precision, 4);
            assert_eq!(min_qty.as_decimal(), dec!(0.0001));
            assert_eq!(max_qty.precision, 4);
            assert_eq!(max_qty.as_decimal(), dec!(9000.0000));
        }
    }
}
