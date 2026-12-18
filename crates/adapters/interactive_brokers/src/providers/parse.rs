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

//! Instrument parsing utilities for converting IB `ContractDetails` to Nautilus instruments.

use std::str::FromStr;

use anyhow::Context;
use ibapi::{
    WireTime,
    contracts::{SecurityType, TradingSession},
};
use indexmap::IndexMap;
use jiff::{
    Timestamp,
    civil::{Date, DateTime, Time},
    tz::{AmbiguousOffset, Offset, TimeZone},
};
use nautilus_core::{
    DurationNanos, UnixNanos, datetime::get_timezone, time::get_atomic_clock_realtime,
};
use nautilus_model::{
    enums::AssetClass,
    identifiers::{
        InstrumentId, Symbol,
        futures::{
            FuturesYearDigits, format_futures_symbol, parse_futures_symbol,
            resolve_futures_year_from_expiry,
        },
    },
    instruments::{
        Cfd, Commodity, CurrencyPair, Equity, FuturesContract, FuturesSpread, IndexInstrument,
        InstrumentAny, OptionContract, OptionSpread,
    },
    types::{Currency, Price, Quantity},
};
use rust_decimal::Decimal;
use time::PrimitiveDateTime;
use ustr::Ustr;

use crate::common::{
    contracts::contract_to_json_with_legs,
    enums::{IbOptionRight, IbSecurityType},
    symbology::expiry_text,
};

const NINETY_DAYS: DurationNanos = DurationNanos::from_days(90);

pub(super) fn last_trade_zone(last_trade: Option<&WireTime>) -> Option<&str> {
    match last_trade? {
        WireTime::Utc(_) => Some("UTC"),
        WireTime::Zoned { zone, .. } => Some(zone.trim()),
        WireTime::Other(_) => None,
    }
}

/// Convert tick size to precision value.
#[must_use]
pub fn tick_size_to_precision(tick_size: f64) -> u8 {
    if tick_size <= 0.0 {
        return 8; // Default precision for zero or negative tick sizes
    }

    // Count decimal places
    let s = format!("{tick_size:.10}");
    let s = s.trim_end_matches('0');
    let parts: Vec<&str> = s.split('.').collect();
    if parts.len() == 2 {
        parts[1].len().min(8) as u8
    } else {
        0
    }
}

/// Convert timestamp string to `UnixNanos`.
///
/// An explicit `YYYYMMDD-HH:MM:SS` string is in UTC. A spaced `YYYYMMDD HH:MM:SS` string
/// can include a time zone, including names with a dash such as `Etc/GMT-4`.
///
/// A date alone takes its time from
/// [`ContractDetails::last_trade_date_time`](ibapi::contracts::ContractDetails::last_trade_date_time)
/// when the details hold one, or from the trading session. The decoder supplies the date
/// and time separately. IB gives the last trade time of a US stock option in New York time
/// even when the requested exchange has another US time zone. Other times without a zone
/// use the contract's `time_zone_id` or UTC if it is empty.
///
/// # Errors
///
/// Returns an error if the timestamp cannot be parsed.
pub fn expiry_timestring_to_unix_nanos(
    expiry: &str,
    details: Option<&ibapi::contracts::ContractDetails>,
) -> anyhow::Result<UnixNanos> {
    expiry_with_last_trade_zone(expiry, details, None)
}

fn expiry_with_last_trade_zone(
    expiry: &str,
    details: Option<&ibapi::contracts::ContractDetails>,
    last_trade_time_zone: Option<&str>,
) -> anyhow::Result<UnixNanos> {
    if expiry.is_empty() {
        anyhow::bail!("Empty expiry string");
    }

    let contract_timezone = details
        .map(|details| details.time_zone_id.as_str())
        .filter(|timezone| !timezone.is_empty())
        .unwrap_or("UTC");
    let last_trade = details
        .map(ibapi::contracts::ContractDetails::last_trade_date_time)
        .transpose()
        .with_context(|| format!("Invalid last trade time for expiry {expiry}"))?
        .flatten();

    let (datetime, timezone) = if expiry.len() == 8
        && let Some(last_trade) = last_trade
    {
        let last_trade = civil_datetime(last_trade);

        if details.is_some_and(|details| {
            details.contract.security_type == Some(SecurityType::Option)
                && details.underlying_security_type == Some(SecurityType::Stock)
                && contract_timezone.starts_with("US/")
        }) {
            // IB labels the New York time with the contract's zone, and renders it in UTC or in
            // the operator's zone by converting from that label, so the label's wall clock is
            // the New York time
            let new_york_time = match last_trade_time_zone {
                Some(zone) => localize_expiry(last_trade, zone, expiry)?
                    .to_zoned(expiry_timezone(contract_timezone, expiry)?)
                    .datetime(),
                None => last_trade,
            };
            (new_york_time, "US/Eastern")
        } else {
            (
                last_trade,
                last_trade_time_zone.unwrap_or(contract_timezone),
            )
        }
    } else if expiry.len() == 8 {
        (expiry_session_close(expiry, details)?, contract_timezone)
    } else if let Some((date, time)) = split_utc_expiry(expiry) {
        (parse_expiry_datetime(date, time, expiry)?, "UTC")
    } else {
        let mut parts = expiry.split_whitespace();
        let date = parts.next().context("Expiry timestamp is missing a date")?;
        let (time, timezone) = read_time_and_zone(parts, contract_timezone, expiry)?;

        (parse_expiry_datetime(date, time, expiry)?, timezone)
    };

    let timestamp = localize_expiry(datetime, timezone, expiry)?;
    let nanos = u64::try_from(timestamp.as_nanosecond())
        .with_context(|| format!("Expiry timestamp precedes the Unix epoch: {expiry}"))?;
    Ok(UnixNanos::new(nanos))
}

fn split_utc_expiry(expiry: &str) -> Option<(&str, &str)> {
    let (date, time) = expiry.split_once('-')?;
    (date.len() == 8 && date.bytes().all(|byte| byte.is_ascii_digit())).then_some((date, time))
}

// Reads `HH:MM:SS [zone]` from the `parts` of `value`, the zone defaulting to
// `default_timezone`
fn read_time_and_zone<'a>(
    mut parts: std::str::SplitWhitespace<'a>,
    default_timezone: &'a str,
    value: &str,
) -> anyhow::Result<(&'a str, &'a str)> {
    let time = parts.next().context("Expiry timestamp is missing a time")?;
    let timezone = parts.next().unwrap_or(default_timezone);
    if parts.next().is_some() {
        anyhow::bail!("Invalid expiry format: {value}");
    }

    Ok((time, timezone))
}

fn parse_expiry_datetime(date: &str, time: &str, expiry: &str) -> anyhow::Result<DateTime> {
    DateTime::strptime("%Y%m%d %H:%M:%S", format!("{date} {time}"))
        .with_context(|| format!("Invalid expiry timestamp: {expiry}"))
}

// Returns the close of the trading session that ends on the `expiry` date. IB lists only the
// coming week of sessions, so a later expiry takes the latest closing time of the listed open
// sessions, which a half day in the week cannot shorten, and midnight when none is listed.
// The close stands in for the last trade time IB omits, such as for a monthly US equity option,
// and can differ from it by the gap between exchange closes (16:00 or 16:15 New York)
fn expiry_session_close(
    expiry: &str,
    details: Option<&ibapi::contracts::ContractDetails>,
) -> anyhow::Result<DateTime> {
    let date = Date::strptime("%Y%m%d", expiry)
        .with_context(|| format!("Invalid expiry timestamp: {expiry}"))?;
    let sessions = match details.map(ibapi::contracts::ContractDetails::trading_sessions) {
        Some(Ok(sessions)) => sessions,
        Some(Err(e)) => {
            log::warn!("Ignoring trading hours for expiry {expiry}: {e}");
            Vec::new()
        }
        None => Vec::new(),
    };
    let closes: Vec<DateTime> = sessions
        .iter()
        .filter_map(|session| match session {
            TradingSession::Open { end, .. } => Some(civil_datetime(*end)),
            TradingSession::Closed(_) => None,
        })
        .collect();

    Ok(closes
        .iter()
        .find(|close| close.date() == date)
        .copied()
        .or_else(|| {
            closes
                .iter()
                .map(|close| close.time())
                .max()
                .map(|time| date.to_datetime(time))
        })
        .unwrap_or_else(|| date.to_datetime(Time::midnight())))
}

fn civil_datetime(value: PrimitiveDateTime) -> DateTime {
    jiff::civil::datetime(
        value.year() as i16,
        u8::from(value.month()) as i8,
        value.day() as i8,
        value.hour() as i8,
        value.minute() as i8,
        value.second() as i8,
        0,
    )
}

fn localize_expiry(datetime: DateTime, timezone: &str, expiry: &str) -> anyhow::Result<Timestamp> {
    if is_utc_zone(timezone) {
        return Ok(Offset::UTC.to_timestamp(datetime)?);
    }

    let zone = expiry_timezone(timezone, expiry)?;

    let ambiguous = zone.to_ambiguous_timestamp(datetime);
    match ambiguous.offset() {
        AmbiguousOffset::Unambiguous { .. } => Ok(ambiguous.unambiguous()?),
        AmbiguousOffset::Fold { .. } => Ok(ambiguous.earlier()?),
        AmbiguousOffset::Gap { .. } => {
            anyhow::bail!("Expiry {expiry} does not exist in timezone '{timezone}'")
        }
    }
}

fn expiry_timezone(timezone: &str, expiry: &str) -> anyhow::Result<TimeZone> {
    get_timezone(timezone)
        .with_context(|| format!("Unknown IB contract timezone '{timezone}' for expiry {expiry}"))
}

fn is_utc_zone(timezone: &str) -> bool {
    timezone.eq_ignore_ascii_case("UTC") || timezone.eq_ignore_ascii_case("Z")
}

/// Parse an IB `ContractDetails` to a Nautilus instrument.
///
/// A futures option names its underlying future as the future's instrument ID does: with two
/// year digits under [`FuturesYearDigits::Two`], otherwise with IB's local symbol.
///
/// # Errors
///
/// Returns an error if IB reports no currency for the contract or parsing fails.
pub fn parse_ib_contract_to_instrument(
    details: &ibapi::contracts::ContractDetails,
    instrument_id: InstrumentId,
    futures_year_digits: FuturesYearDigits,
) -> anyhow::Result<InstrumentAny> {
    parse_ib_contract_with_last_trade_zone(details, None, instrument_id, futures_year_digits)
}

pub(super) fn parse_ib_contract_with_last_trade_zone(
    details: &ibapi::contracts::ContractDetails,
    last_trade_time_zone: Option<&str>,
    instrument_id: InstrumentId,
    futures_year_digits: FuturesYearDigits,
) -> anyhow::Result<InstrumentAny> {
    anyhow::ensure!(
        !details.contract.currency.as_str().is_empty(),
        "IB reported no currency for contract {} ({})",
        details.contract.contract_id,
        details.contract.local_symbol
    );

    let sec_type = details.contract.security_type.as_ref().with_context(|| {
        format!(
            "IB reported no security type for contract {}",
            details.contract.contract_id
        )
    })?;

    match sec_type {
        SecurityType::Stock => parse_equity_contract(details, instrument_id),
        SecurityType::ForexPair => parse_forex_contract(details, instrument_id),
        SecurityType::Crypto => parse_crypto_contract(details, instrument_id),
        SecurityType::Future | SecurityType::ContinuousFuture => {
            parse_futures_contract(details, last_trade_time_zone, instrument_id)
        }
        SecurityType::Option | SecurityType::FuturesOption => parse_option_contract(
            details,
            last_trade_time_zone,
            instrument_id,
            futures_year_digits,
        ),
        SecurityType::Index => parse_index_contract(details, instrument_id),
        SecurityType::CFD => parse_cfd_contract(details, instrument_id),
        SecurityType::Commodity => parse_commodity_contract(details, instrument_id),
        SecurityType::Bond => parse_bond_contract(details, instrument_id),
        _ => anyhow::bail!("Unsupported security type: {sec_type:?}"),
    }
}

fn ib_contract_info(details: &ibapi::contracts::ContractDetails) -> nautilus_core::Params {
    let mut info = ib_contract_info_for_contract(&details.contract, details.price_magnifier);
    info.insert(
        "orderTypes".to_string(),
        serde_json::Value::from(details.order_types.join(",")),
    );
    nautilus_core::Params::new(info)
}

fn ib_contract_info_for_contract(
    contract: &ibapi::contracts::Contract,
    price_magnifier: i32,
) -> IndexMap<String, serde_json::Value> {
    IndexMap::from([
        ("contract".to_string(), contract_to_json_with_legs(contract)),
        (
            "priceMagnifier".to_string(),
            serde_json::Value::from(price_magnifier),
        ),
    ])
}

fn sec_type_to_asset_class(sec_type: Option<&SecurityType>) -> AssetClass {
    match sec_type.and_then(|sec_type| IbSecurityType::try_from(sec_type).ok()) {
        Some(IbSecurityType::Stock) => AssetClass::Equity,
        Some(IbSecurityType::Index) => AssetClass::Index,
        Some(IbSecurityType::ForexPair) => AssetClass::FX,
        Some(IbSecurityType::Bond) => AssetClass::Debt,
        Some(IbSecurityType::Commodity) => AssetClass::Commodity,
        Some(IbSecurityType::Future) => AssetClass::Index,
        _ => AssetClass::Equity,
    }
}

/// Parse equity contract (STK).
fn parse_equity_contract(
    details: &ibapi::contracts::ContractDetails,
    instrument_id: InstrumentId,
) -> anyhow::Result<InstrumentAny> {
    let price_precision = tick_size_to_precision(details.min_tick);
    let timestamp = get_atomic_clock_realtime().get_time_ns();

    let instrument = Equity::builder()
        .instrument_id(instrument_id)
        .raw_symbol(Symbol::new_checked(details.contract.local_symbol.as_str())?)
        .currency(Currency::from_str(details.contract.currency.as_str())?)
        .price_precision(price_precision)
        .price_increment(Price::new_checked(details.min_tick, price_precision)?)
        .lot_size(equity_lot_size(details))
        .info(ib_contract_info(details))
        .ts_event(timestamp)
        .ts_init(timestamp)
        .build()?;

    Ok(InstrumentAny::from(instrument))
}

// IB states a board lot, such as 400 shares of HSBC on SEHK, as a whole-share size increment; a
// stock IB trades in fractions, as on US exchanges, keeps the standard lot of 100
fn equity_lot_size(details: &ibapi::contracts::ContractDetails) -> Quantity {
    match details.size_increment {
        Some(increment) if increment >= 1.0 && increment.fract() == 0.0 => {
            Quantity::new(increment, 0)
        }
        _ => Quantity::new(100.0, 0),
    }
}

/// Parse forex contract (CASH).
fn parse_forex_contract(
    details: &ibapi::contracts::ContractDetails,
    instrument_id: InstrumentId,
) -> anyhow::Result<InstrumentAny> {
    let price_precision = tick_size_to_precision(details.min_tick);
    let (size_precision, size_increment, min_quantity) = parse_contract_size_rules(details, 1.0)?;
    let timestamp = get_atomic_clock_realtime().get_time_ns();

    let instrument = CurrencyPair::builder()
        .instrument_id(instrument_id)
        .raw_symbol(Symbol::new_checked(details.contract.local_symbol.as_str())?)
        .base_currency(Currency::from_str(details.contract.symbol.as_str())?)
        .quote_currency(Currency::from_str(details.contract.currency.as_str())?)
        .price_precision(price_precision)
        .size_precision(size_precision)
        .price_increment(Price::new_checked(details.min_tick, price_precision)?)
        .size_increment(size_increment)
        .maybe_min_quantity(min_quantity)
        .info(ib_contract_info(details))
        .ts_event(timestamp)
        .ts_init(timestamp)
        .build()?;

    Ok(InstrumentAny::from(instrument))
}

/// Parse crypto contract (CRYPTO).
fn parse_crypto_contract(
    details: &ibapi::contracts::ContractDetails,
    instrument_id: InstrumentId,
) -> anyhow::Result<InstrumentAny> {
    let price_precision = tick_size_to_precision(details.min_tick);
    let (size_precision, size_increment, min_quantity) =
        parse_contract_size_rules(details, 0.00000001)?;
    let timestamp = get_atomic_clock_realtime().get_time_ns();

    let instrument = CurrencyPair::builder()
        .instrument_id(instrument_id)
        .raw_symbol(Symbol::new_checked(details.contract.local_symbol.as_str())?)
        .base_currency(Currency::from_str(details.contract.symbol.as_str())?)
        .quote_currency(Currency::from_str(details.contract.currency.as_str())?)
        .price_precision(price_precision)
        .size_precision(size_precision)
        .price_increment(Price::new_checked(details.min_tick, price_precision)?)
        .size_increment(size_increment)
        .maybe_min_quantity(min_quantity)
        .info(ib_contract_info(details))
        .ts_event(timestamp)
        .ts_init(timestamp)
        .build()?;

    Ok(InstrumentAny::from(instrument))
}

fn multiplier_text(details: &ibapi::contracts::ContractDetails) -> String {
    details
        .contract
        .multiplier
        .map_or_else(String::new, |multiplier| multiplier.to_string())
}

fn parse_contract_multiplier(multiplier: &str, default: f64) -> Quantity {
    if multiplier.is_empty() {
        return Quantity::new(default, 0);
    }

    Quantity::from_str(multiplier).unwrap_or_else(|e| {
        log::warn!(
            "Failed to parse IB contract multiplier '{multiplier}', using default {default}: {e}"
        );
        Quantity::new(default, 0)
    })
}

/// Parse futures contract (FUT).
fn parse_futures_contract(
    details: &ibapi::contracts::ContractDetails,
    last_trade_time_zone: Option<&str>,
    instrument_id: InstrumentId,
) -> anyhow::Result<InstrumentAny> {
    let price_precision = tick_size_to_precision(details.min_tick);
    let timestamp = get_atomic_clock_realtime().get_time_ns();

    let expiry = expiry_text(&details.contract.last_trade_date_or_contract_month);

    let expiration_ns = match expiry_with_last_trade_zone(
        &expiry,
        Some(details),
        last_trade_time_zone,
    ) {
        Ok(expiration_ns) => expiration_ns,
        // Continuous futures can report contract details without a last-trade date.
        Err(e)
            if matches!(
                details.contract.security_type,
                Some(SecurityType::ContinuousFuture)
            ) =>
        {
            log::warn!(
                "Continuous future {} reported expiry '{expiry}', defaulting to 90 days out: {e}",
                details.contract.symbol.as_str(),
            );
            timestamp + NINETY_DAYS
        }
        Err(e) => {
            return Err(e).with_context(|| format!("Failed to parse futures expiry '{expiry}'"));
        }
    };

    let activation_ns = activation_from_expiration(expiration_ns);

    let multiplier = parse_contract_multiplier(&multiplier_text(details), 1.0);
    let raw_symbol = if matches!(
        details.contract.security_type,
        Some(SecurityType::ContinuousFuture)
    ) && !details.contract.symbol.as_str().is_empty()
    {
        details.contract.symbol.as_str()
    } else {
        details.contract.local_symbol.as_str()
    };

    let instrument = FuturesContract::builder()
        .instrument_id(instrument_id)
        .raw_symbol(Symbol::new_checked(raw_symbol)?)
        .asset_class(sec_type_to_asset_class(
            details.underlying_security_type.as_ref(),
        ))
        .underlying(Ustr::from(details.underlying_symbol.as_str()))
        .activation_ns(activation_ns)
        .expiration_ns(expiration_ns)
        .currency(Currency::from_str(details.contract.currency.as_str())?)
        .price_precision(price_precision)
        .price_increment(Price::new_checked(details.min_tick, price_precision)?)
        .multiplier(multiplier)
        .lot_size(Quantity::new(1.0, 0))
        .info(ib_contract_info(details))
        .ts_event(timestamp)
        .ts_init(timestamp)
        .build()
        .with_context(|| format!("Failed to build IB future {instrument_id}"))?;

    Ok(InstrumentAny::from(instrument))
}

/// Parse option contract (OPT).
fn parse_option_contract(
    details: &ibapi::contracts::ContractDetails,
    last_trade_time_zone: Option<&str>,
    instrument_id: InstrumentId,
    futures_year_digits: FuturesYearDigits,
) -> anyhow::Result<InstrumentAny> {
    let price_precision = tick_size_to_precision(details.min_tick);
    let timestamp = get_atomic_clock_realtime().get_time_ns();

    let expiry = expiry_text(&details.contract.last_trade_date_or_contract_month);
    let expiration_ns = expiry_with_last_trade_zone(&expiry, Some(details), last_trade_time_zone)
        .with_context(|| format!("Failed to parse option expiry '{expiry}'"))?;

    let activation_ns = activation_from_expiration(expiration_ns);

    let option_kind = details
        .contract
        .right
        .map(IbOptionRight::from)
        .context("Option contract missing right")?
        .option_kind();

    let multiplier = parse_contract_multiplier(&multiplier_text(details), 100.0);
    let asset_class = sec_type_to_asset_class(details.underlying_security_type.as_ref());

    // Contract details report a magnified contract's strike in the currency unit, unlike its
    // market data, which is in the magnified sub-unit
    let strike = details.contract.strike.unwrap_or_default();

    let underlying = if details.underlying_security_type == Some(SecurityType::Index)
        && !details.underlying_symbol.starts_with('^')
    {
        format!("^{}", details.underlying_symbol)
    } else if details.underlying_security_type == Some(SecurityType::Future)
        && futures_year_digits == FuturesYearDigits::Two
    {
        parse_futures_symbol(&details.underlying_symbol)
            .and_then(|parsed| {
                let year = resolve_futures_year_from_expiry(
                    parsed.year_digits,
                    expiry.get(..4)?.parse::<i32>().ok()?,
                )?;
                format_futures_symbol(
                    parsed.root,
                    parsed.month_code,
                    year,
                    futures_year_digits.into(),
                )
            })
            .unwrap_or_else(|| details.underlying_symbol.clone())
    } else {
        details.underlying_symbol.clone()
    };

    let currency = Currency::from_str(details.contract.currency.as_str())?;
    let instrument = OptionContract::builder()
        .instrument_id(instrument_id)
        .raw_symbol(Symbol::new_checked(details.contract.local_symbol.as_str())?)
        .asset_class(asset_class)
        .underlying(Ustr::from(underlying.as_str()))
        .option_kind(option_kind)
        .strike_price(Price::new_checked(strike, price_precision)?)
        .quote_currency(currency)
        .settlement_currency(currency)
        .strike_currency(currency)
        .activation_ns(activation_ns)
        .expiration_ns(expiration_ns)
        .price_precision(price_precision)
        .price_increment(Price::new_checked(details.min_tick, price_precision)?)
        .multiplier(multiplier)
        .lot_size(multiplier)
        .info(ib_contract_info(details))
        .ts_event(timestamp)
        .ts_init(timestamp)
        .build()
        .with_context(|| format!("Failed to build IB option {instrument_id}"))?;

    Ok(InstrumentAny::from(instrument))
}

fn activation_from_expiration(expiration_ns: UnixNanos) -> UnixNanos {
    expiration_ns.checked_sub(NINETY_DAYS).unwrap_or_default()
}

fn parse_contract_size_rules(
    details: &ibapi::contracts::ContractDetails,
    default_increment: f64,
) -> anyhow::Result<(u8, Quantity, Option<Quantity>)> {
    let size_increment = details
        .size_increment
        .or(details.min_size)
        .unwrap_or(default_increment);
    let size_precision = details.min_size.map_or_else(
        || tick_size_to_precision(size_increment),
        |min_size| tick_size_to_precision(min_size).max(tick_size_to_precision(size_increment)),
    );
    let min_quantity = details
        .min_size
        .map(|min_size| Quantity::new_checked(min_size, size_precision))
        .transpose()?;

    Ok((
        size_precision,
        Quantity::new_checked(size_increment, size_precision)?,
        min_quantity,
    ))
}

/// Parse index contract (IND).
///
/// Note: Indices are typically not directly tradable. This creates a `CurrencyPair`
/// representation as a placeholder until `IndexInstrument` type is available.
fn parse_index_contract(
    details: &ibapi::contracts::ContractDetails,
    instrument_id: InstrumentId,
) -> anyhow::Result<InstrumentAny> {
    let price_precision = tick_size_to_precision(details.min_tick);
    let (size_precision, size_increment, _) = parse_contract_size_rules(details, 1.0)?;
    let timestamp = get_atomic_clock_realtime().get_time_ns();

    let instrument = IndexInstrument::builder()
        .instrument_id(instrument_id)
        .raw_symbol(Symbol::new_checked(details.contract.local_symbol.as_str())?)
        .currency(Currency::from_str(details.contract.currency.as_str())?)
        .price_precision(price_precision)
        .size_precision(size_precision)
        .price_increment(Price::new_checked(details.min_tick, price_precision)?)
        .size_increment(size_increment)
        .info(ib_contract_info(details))
        .ts_event(timestamp)
        .ts_init(timestamp)
        .build()?;

    Ok(InstrumentAny::from(instrument))
}

/// Parse a spread instrument ID into an `OptionSpread` instrument.
///
/// Uses contract details from the first leg to determine spread properties.
///
/// # Errors
///
/// Returns an error if parsing fails.
pub fn parse_spread_instrument_id(
    instrument_id: InstrumentId,
    leg_contract_details: &[(&ibapi::contracts::ContractDetails, Option<&str>)],
    timestamp_ns: Option<UnixNanos>,
) -> anyhow::Result<OptionSpread> {
    if leg_contract_details.is_empty() {
        anyhow::bail!("leg_contract_details must be provided");
    }

    // Use contract details from first leg
    let (first_details, _) = leg_contract_details[0];
    let first_contract = &first_details.contract;

    let currency = Currency::from(first_contract.currency.to_string());
    let underlying = if first_details.underlying_symbol.is_empty() {
        Ustr::from(first_contract.symbol.as_str())
    } else {
        Ustr::from(first_details.underlying_symbol.as_str())
    };

    let multiplier_str = multiplier_text(first_details);
    let multiplier =
        Quantity::from_str(&multiplier_str).unwrap_or_else(|_| Quantity::new(100.0, 0)); // Default to 100 for options

    let asset_class = match first_contract.security_type {
        Some(SecurityType::FuturesOption) => AssetClass::Index, // Futures options
        None => anyhow::bail!("IB reported no security type for the first spread leg"),
        _ => AssetClass::Equity, // Equity options
    };

    // Calculate price precision and increment from the finest leg tick.
    let min_tick = leg_contract_details
        .iter()
        .map(|(details, _)| details.min_tick)
        .fold(first_details.min_tick, f64::min);
    let price_precision = tick_size_to_precision(min_tick);
    let price_increment = Price::new(min_tick, price_precision);

    // Use provided timestamp or current time
    let timestamp = timestamp_ns.unwrap_or_else(|| get_atomic_clock_realtime().get_time_ns());

    // For options spreads, lot size equals multiplier (same as individual option contracts)
    let lot_size = multiplier;
    let (activation_ns, expiration_ns) = spread_dates(leg_contract_details)?;

    let spread = OptionSpread::builder()
        .instrument_id(instrument_id)
        .raw_symbol(Symbol::from(instrument_id.symbol.as_str()))
        .asset_class(asset_class)
        .underlying(underlying)
        .strategy_type(Ustr::from("SPREAD"))
        .activation_ns(activation_ns)
        .expiration_ns(expiration_ns)
        .currency(currency)
        .price_precision(price_precision)
        .price_increment(price_increment)
        .multiplier(multiplier)
        .lot_size(lot_size)
        .margin_init(Decimal::ZERO)
        .margin_maint(Decimal::ZERO)
        .ts_event(timestamp)
        .ts_init(timestamp)
        .build()?;

    Ok(spread)
}

pub fn parse_option_spread_instrument_id(
    instrument_id: InstrumentId,
    leg_contract_details: &[(&ibapi::contracts::ContractDetails, Option<&str>)],
    bag_contract: Option<&ibapi::contracts::Contract>,
    timestamp_ns: Option<UnixNanos>,
) -> anyhow::Result<OptionSpread> {
    let mut spread = parse_spread_instrument_id(instrument_id, leg_contract_details, timestamp_ns)?;
    spread.info = bag_contract
        .map(|contract| {
            ib_contract_info_for_contract(contract, leg_contract_details[0].0.price_magnifier)
        })
        .map(nautilus_core::Params::new);
    Ok(spread)
}

pub fn parse_futures_spread_instrument_id(
    instrument_id: InstrumentId,
    leg_contract_details: &[(&ibapi::contracts::ContractDetails, Option<&str>)],
    bag_contract: Option<&ibapi::contracts::Contract>,
    timestamp_ns: Option<UnixNanos>,
) -> anyhow::Result<FuturesSpread> {
    if leg_contract_details.is_empty() {
        anyhow::bail!("leg_contract_details must be provided");
    }

    let (first_details, _) = leg_contract_details[0];
    let first_contract = &first_details.contract;
    let currency = Currency::from(first_contract.currency.to_string());
    let underlying = if first_details.underlying_symbol.is_empty() {
        Ustr::from(first_contract.symbol.as_str())
    } else {
        Ustr::from(first_details.underlying_symbol.as_str())
    };

    let multiplier = Quantity::from_str(&multiplier_text(first_details))
        .unwrap_or_else(|_| Quantity::new(1.0, 0));
    let min_tick = leg_contract_details
        .iter()
        .map(|(details, _)| details.min_tick)
        .fold(first_details.min_tick, f64::min);
    let price_precision = tick_size_to_precision(min_tick);
    let price_increment = Price::new(min_tick, price_precision);
    let timestamp = timestamp_ns.unwrap_or_else(|| get_atomic_clock_realtime().get_time_ns());
    let (activation_ns, expiration_ns) = spread_dates(leg_contract_details)?;

    Ok(FuturesSpread::builder()
        .instrument_id(instrument_id)
        .raw_symbol(Symbol::from(instrument_id.symbol.as_str()))
        .asset_class(AssetClass::Index)
        .underlying(underlying)
        .strategy_type(Ustr::from("SPREAD"))
        .activation_ns(activation_ns)
        .expiration_ns(expiration_ns)
        .currency(currency)
        .price_precision(price_precision)
        .price_increment(price_increment)
        .multiplier(multiplier)
        .lot_size(Quantity::new(1.0, 0))
        .margin_init(Decimal::ZERO)
        .margin_maint(Decimal::ZERO)
        .maybe_info(
            bag_contract
                .map(|contract| {
                    ib_contract_info_for_contract(contract, first_details.price_magnifier)
                })
                .map(nautilus_core::Params::new),
        )
        .ts_event(timestamp)
        .ts_init(timestamp)
        .build()?)
}

pub fn parse_spread_instrument_any(
    instrument_id: InstrumentId,
    leg_contract_details: &[(&ibapi::contracts::ContractDetails, Option<&str>)],
    bag_contract: Option<&ibapi::contracts::Contract>,
    timestamp_ns: Option<UnixNanos>,
) -> anyhow::Result<InstrumentAny> {
    let has_future = leg_contract_details.iter().any(|(details, _)| {
        matches!(
            details.contract.security_type,
            Some(SecurityType::Future | SecurityType::ContinuousFuture)
        )
    });

    if has_future {
        Ok(InstrumentAny::from(parse_futures_spread_instrument_id(
            instrument_id,
            leg_contract_details,
            bag_contract,
            timestamp_ns,
        )?))
    } else {
        Ok(InstrumentAny::from(parse_option_spread_instrument_id(
            instrument_id,
            leg_contract_details,
            bag_contract,
            timestamp_ns,
        )?))
    }
}

pub(super) fn spread_dates(
    legs: &[(&ibapi::contracts::ContractDetails, Option<&str>)],
) -> anyhow::Result<(UnixNanos, UnixNanos)> {
    let mut expiration: Option<UnixNanos> = None;

    for &(details, last_trade_time_zone) in legs {
        if !matches!(
            details.contract.security_type,
            Some(
                SecurityType::Future
                    | SecurityType::ContinuousFuture
                    | SecurityType::Option
                    | SecurityType::FuturesOption
            )
        ) {
            continue;
        }
        let mut expiry = expiry_text(&details.contract.last_trade_date_or_contract_month);
        if expiry.len() < 8
            && let Some(date) = details.contract.last_trade_date
        {
            expiry = format!(
                "{:04}{:02}{:02}",
                date.year(),
                u8::from(date.month()),
                date.day()
            );
        }
        let leg_expiration =
            expiry_with_last_trade_zone(&expiry, Some(details), last_trade_time_zone)
                .with_context(|| {
                    format!(
                        "Failed to parse expiry for spread leg {}",
                        details.contract.local_symbol
                    )
                })?;
        expiration =
            Some(expiration.map_or(leg_expiration, |expiration| expiration.min(leg_expiration)));
    }
    let expiration = expiration.unwrap_or_default();
    Ok((activation_from_expiration(expiration), expiration))
}

/// Parse CFD contract (CFD).
fn parse_cfd_contract(
    details: &ibapi::contracts::ContractDetails,
    instrument_id: InstrumentId,
) -> anyhow::Result<InstrumentAny> {
    let price_precision = tick_size_to_precision(details.min_tick);
    let (size_precision, size_increment, min_quantity) = parse_contract_size_rules(details, 1.0)?;
    let timestamp = get_atomic_clock_realtime().get_time_ns();

    let base_currency = details
        .contract
        .local_symbol
        .contains('.')
        .then(|| Currency::from_str(details.contract.symbol.as_str()))
        .transpose()?;

    let instrument = Cfd::builder()
        .instrument_id(instrument_id)
        .raw_symbol(Symbol::new_checked(details.contract.local_symbol.as_str())?)
        .asset_class(sec_type_to_asset_class(
            details.underlying_security_type.as_ref(),
        ))
        .maybe_base_currency(base_currency)
        .quote_currency(Currency::from_str(details.contract.currency.as_str())?)
        .price_precision(price_precision)
        .size_precision(size_precision)
        .price_increment(Price::new_checked(details.min_tick, price_precision)?)
        .size_increment(size_increment)
        .maybe_min_quantity(min_quantity)
        .info(ib_contract_info(details))
        .ts_event(timestamp)
        .ts_init(timestamp)
        .build()?;

    Ok(InstrumentAny::from(instrument))
}

/// Parse commodity contract (CMDTY).
fn parse_commodity_contract(
    details: &ibapi::contracts::ContractDetails,
    instrument_id: InstrumentId,
) -> anyhow::Result<InstrumentAny> {
    let price_precision = tick_size_to_precision(details.min_tick);
    let (size_precision, size_increment, min_quantity) = parse_contract_size_rules(details, 1.0)?;
    let timestamp = get_atomic_clock_realtime().get_time_ns();

    let instrument = Commodity::builder()
        .instrument_id(instrument_id)
        .raw_symbol(Symbol::new_checked(details.contract.local_symbol.as_str())?)
        .asset_class(AssetClass::Commodity)
        .quote_currency(Currency::from_str(details.contract.currency.as_str())?)
        .price_precision(price_precision)
        .size_precision(size_precision)
        .price_increment(Price::new_checked(details.min_tick, price_precision)?)
        .size_increment(size_increment)
        .maybe_min_quantity(min_quantity)
        .info(ib_contract_info(details))
        .ts_event(timestamp)
        .ts_init(timestamp)
        .build()?;

    Ok(InstrumentAny::from(instrument))
}

/// Parse bond contract (BOND).
fn parse_bond_contract(
    details: &ibapi::contracts::ContractDetails,
    instrument_id: InstrumentId,
) -> anyhow::Result<InstrumentAny> {
    // Use Equity as a placeholder until Bond type is available in Rust model
    // Note: This is a limitation of the current Nautilus Rust model, not the IB adapter
    let price_precision = tick_size_to_precision(details.min_tick);
    let timestamp = get_atomic_clock_realtime().get_time_ns();

    // ISIN could be extracted from `security_id` if needed
    let instrument = Equity::builder()
        .instrument_id(instrument_id)
        .raw_symbol(Symbol::new_checked(details.contract.local_symbol.as_str())?)
        .currency(Currency::from_str(details.contract.currency.as_str())?)
        .price_precision(price_precision)
        .price_increment(Price::new_checked(details.min_tick, price_precision)?)
        // Standard lot size for bonds
        .lot_size(Quantity::new(1.0, 0))
        .info(ib_contract_info(details))
        .ts_event(timestamp)
        .ts_init(timestamp)
        .build()?;

    Ok(InstrumentAny::from(instrument))
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, rc::Rc};

    use ibapi::contracts::{
        Contract, ContractDetails, Currency, Exchange, OptionRight, SecurityType, Symbol,
    };
    use nautilus_common::{cache::Cache, clock::VirtualClock};
    use nautilus_core::UnixNanos;
    use nautilus_execution::{
        matching_engine::{OrderMatchingEngine, config::OrderMatchingEngineConfig},
        models::{
            fee::{FeeModelAny, MakerTakerFeeModel},
            fill::FillModelHandle,
        },
    };
    use nautilus_model::{
        enums::{AccountType, AssetClass, BookType, OmsType, OrderSide, OrderType},
        events::OrderEventAny,
        identifiers::{
            AccountId, InstrumentId, Symbol as NautilusSymbol, Venue, futures::FuturesYearDigits,
        },
        instruments::{Instrument, InstrumentAny},
        orders::OrderTestBuilder,
        types::{Price, Quantity},
    };
    use rstest::rstest;
    use ustr::Ustr;

    use super::{
        expiry_timestring_to_unix_nanos, expiry_with_last_trade_zone, last_trade_zone,
        parse_contract_multiplier, parse_ib_contract_to_instrument,
        parse_ib_contract_with_last_trade_zone, parse_option_spread_instrument_id,
        parse_spread_instrument_any,
    };

    #[rstest]
    fn test_parse_crypto_contract_creates_spot_currency_pair() {
        let details = ContractDetails {
            contract: Contract {
                symbol: Symbol::from("BTC"),
                security_type: Some(SecurityType::Crypto),
                exchange: Exchange::from("PAXOS"),
                currency: Currency::from("USD"),
                local_symbol: String::from("BTC.USD"),
                ..Default::default()
            },
            min_tick: 0.01,
            min_size: Some(0.0001),
            size_increment: Some(0.0001),
            ..Default::default()
        };

        let instrument_id = InstrumentId::from("BTC/USD.PAXOS");

        let instrument =
            parse_ib_contract_to_instrument(&details, instrument_id, FuturesYearDigits::DEFAULT)
                .unwrap();

        let InstrumentAny::CurrencyPair(pair) = instrument else {
            panic!("expected spot currency pair");
        };

        assert_eq!(pair.base_currency.code.as_str(), "BTC");
        assert_eq!(pair.quote_currency.code.as_str(), "USD");
        assert_eq!(pair.size_precision, 4);
        assert_eq!(pair.size_increment, Quantity::from("0.0001"));
    }

    #[rstest]
    fn test_expiry_session_end_uses_contract_timezone() {
        let details = ContractDetails {
            time_zone_id: String::from("America/New_York"),
            trading_hours: vec![String::from("20260313:0930-20260313:1600")],
            ..Default::default()
        };

        let expiry = expiry_timestring_to_unix_nanos("20260313", Some(&details)).unwrap();
        let expected = "2026-03-13T20:00:00Z".parse::<jiff::Timestamp>().unwrap();

        assert_eq!(
            expiry.as_u64(),
            u64::try_from(expected.as_nanosecond()).unwrap()
        );
    }

    #[rstest]
    #[case::listed_session_closes_later_than_expiry(
        vec!["20260929:0930-20260929:1600", "20260930:0930-20260930:1600", "20261001:CLOSED"],
        "2026-10-30T20:00:00Z"
    )]
    #[case::overnight_sessions(
        vec!["20260928:1700-20260929:1600", "20260929:1700-20260930:1600"],
        "2026-10-30T20:00:00Z"
    )]
    #[case::half_day_listed_last(
        vec!["20261125:0930-20261125:1615", "20261126:CLOSED", "20261127:0930-20261127:1315"],
        "2026-10-30T20:15:00Z"
    )]
    #[case::only_closed_sessions(vec!["20261001:CLOSED"], "2026-10-30T04:00:00Z")]
    #[case::no_sessions(vec![], "2026-10-30T04:00:00Z")]
    #[case::malformed_sessions(vec!["20260929:0930-1600"], "2026-10-30T04:00:00Z")]
    fn test_expiry_beyond_listed_sessions_uses_latest_session_close(
        #[case] trading_hours: Vec<&str>,
        #[case] expected: &str,
    ) {
        let details = ContractDetails {
            time_zone_id: String::from("America/New_York"),
            trading_hours: trading_hours.into_iter().map(String::from).collect(),
            ..Default::default()
        };

        let expiry = expiry_timestring_to_unix_nanos("20261030", Some(&details)).unwrap();
        let expected = expected.parse::<jiff::Timestamp>().unwrap();

        assert_eq!(
            expiry.as_u64(),
            u64::try_from(expected.as_nanosecond()).unwrap()
        );
    }

    #[rstest]
    fn test_expiry_overnight_session_closes_on_expiry_date() {
        let details = ContractDetails {
            time_zone_id: String::from("US/Central"),
            trading_hours: vec![
                String::from("20260928:1700-20260929:1600"),
                String::from("20260929:1700-20260930:1600"),
            ],
            ..Default::default()
        };

        let expiry = expiry_timestring_to_unix_nanos("20260929", Some(&details)).unwrap();
        let expected = "2026-09-29T21:00:00Z".parse::<jiff::Timestamp>().unwrap();

        assert_eq!(
            expiry.as_u64(),
            u64::try_from(expected.as_nanosecond()).unwrap()
        );
    }

    #[rstest]
    #[case::future(SecurityType::Future, None, "US/Central", "2026-12-18T14:30:00Z")]
    #[case::index_option(
        SecurityType::Option,
        Some(SecurityType::Index),
        "US/Central",
        "2026-12-18T14:30:00Z"
    )]
    #[case::non_us_stock_option(
        SecurityType::Option,
        Some(SecurityType::Stock),
        "Europe/London",
        "2026-12-18T08:30:00Z"
    )]
    #[case::bond(SecurityType::Bond, None, "US/Central", "2026-12-18T14:30:00Z")]
    #[case::no_zone(SecurityType::Future, None, "", "2026-12-18T08:30:00Z")]
    fn test_expiry_date_takes_last_trade_time_over_session(
        #[case] security_type: SecurityType,
        #[case] underlying_security_type: Option<SecurityType>,
        #[case] time_zone_id: &str,
        #[case] expected: &str,
    ) {
        let details = ContractDetails {
            contract: Contract {
                security_type: Some(security_type),
                last_trade_date_or_contract_month: "20261218".parse().ok(),
                ..Default::default()
            },
            underlying_security_type,
            time_zone_id: time_zone_id.to_string(),
            last_trade_time: String::from("08:30:00"),
            trading_hours: vec![String::from("20261218:1700-20261219:1600")],
            ..Default::default()
        };

        let expiry = expiry_timestring_to_unix_nanos("20261218", Some(&details)).unwrap();
        let expected = expected.parse::<jiff::Timestamp>().unwrap();

        assert_eq!(
            expiry.as_u64(),
            u64::try_from(expected.as_nanosecond()).unwrap()
        );
    }

    // Paper TWS answered a query for the US Treasury 912810TM0 with this bond: no symbol, no
    // currency, and the local symbol IBCID598796519
    #[rstest]
    fn test_contract_without_currency_is_an_error() {
        let details = ContractDetails {
            contract: Contract {
                contract_id: 598_796_519,
                security_type: Some(SecurityType::Bond),
                exchange: Exchange::from("SMART"),
                currency: ibapi::contracts::Currency::from(""),
                local_symbol: "IBCID598796519".to_string(),
                trading_class: "US-T".to_string(),
                ..Default::default()
            },
            min_tick: 0.00001,
            ..Default::default()
        };

        let result = parse_ib_contract_to_instrument(
            &details,
            InstrumentId::from("IBCID598796519.SMART"),
            FuturesYearDigits::DEFAULT,
        );

        assert_eq!(
            result.unwrap_err().to_string(),
            "IB reported no currency for contract 598796519 (IBCID598796519)"
        );
    }

    #[rstest]
    #[case::dashed_utc("20261214-15:16:00", "US/Central", "2026-12-14T15:16:00Z")]
    #[case::dashed_utc_no_metadata("20261214-15:16:00", "", "2026-12-14T15:16:00Z")]
    #[case::dashed_utc_matching_metadata("20261214-15:16:00", "UTC", "2026-12-14T15:16:00Z")]
    #[case::spaced_central("20261214 15:16:00 US/Central", "US/Central", "2026-12-14T21:16:00Z")]
    #[case::spaced_offset("20261214 15:16:00 Etc/GMT-4", "US/Central", "2026-12-14T11:16:00Z")]
    #[case::spaced_offset_no_metadata("20261214 15:16:00 Etc/GMT-4", "", "2026-12-14T11:16:00Z")]
    #[case::spaced_offset_matching_metadata(
        "20261214 15:16:00 Etc/GMT-4",
        "Etc/GMT-4",
        "2026-12-14T11:16:00Z"
    )]
    #[tokio::test]
    async fn test_wire_future_expiry(
        #[case] wire_expiry: &str,
        #[case] metadata_zone: &str,
        #[case] expected: &str,
    ) {
        let (instrument, details) = wire_future_expiry(wire_expiry, metadata_zone).await;
        let expiry = instrument.expiration_ns().unwrap().to_datetime_utc();
        assert_eq!(expiry, expected.parse::<jiff::Timestamp>().unwrap());
        assert_eq!(
            details.contract.last_trade_date_or_contract_month,
            Some("20261214".parse().unwrap())
        );
        assert_eq!(details.last_trade_time, "15:16:00");
        assert_eq!(details.time_zone_id, metadata_zone);
    }

    // The contract details of both expiries are identical, so only the last-trade time the
    // library keeps from the wire can tell the UTC instant from the US/Central one
    #[rstest]
    #[tokio::test]
    async fn test_wire_future_expiry_keeps_explicit_zone() {
        let (utc, utc_details) = wire_future_expiry("20261214-15:16:00", "US/Central").await;
        let (central, central_details) =
            wire_future_expiry("20261214 15:16:00 US/Central", "US/Central").await;
        assert_eq!(utc_details, central_details);
        assert_eq!(
            utc.expiration_ns().unwrap().to_datetime_utc(),
            "2026-12-14T15:16:00Z".parse::<jiff::Timestamp>().unwrap(),
        );
        assert_eq!(
            central.expiration_ns().unwrap().to_datetime_utc(),
            "2026-12-14T21:16:00Z".parse::<jiff::Timestamp>().unwrap(),
        );
    }

    async fn wire_future_expiry(
        wire_expiry: &str,
        metadata_zone: &str,
    ) -> (InstrumentAny, ContractDetails) {
        use tokio::io::AsyncWriteExt;

        use crate::{
            config::InteractiveBrokersInstrumentProviderConfig,
            providers::instruments::InteractiveBrokersInstrumentProvider,
            stubs::{
                accept_fake_tws, frame_message_id, proto_bytes_field, proto_double_field,
                proto_frame, proto_varint_field, proto_varint_value, read_ib_frame,
            },
        };

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let server = async {
            let mut socket = accept_fake_tws(&listener).await;
            let request = read_ib_frame(&mut socket).await.unwrap();
            assert_eq!(frame_message_id(&request), 209);
            let request_id = proto_varint_value(&request[5..]) as u64;

            let mut contract = Vec::new();
            proto_varint_field(&mut contract, 1, 515_416_632);
            proto_bytes_field(&mut contract, 2, b"ES");
            proto_bytes_field(&mut contract, 3, b"FUT");
            proto_bytes_field(&mut contract, 4, wire_expiry.as_bytes());
            proto_double_field(&mut contract, 7, 50.0);
            proto_bytes_field(&mut contract, 8, b"CME");
            proto_bytes_field(&mut contract, 10, b"USD");
            proto_bytes_field(&mut contract, 11, b"ESZ6");

            let mut details = Vec::new();
            proto_bytes_field(&mut details, 2, b"0.25");
            proto_bytes_field(&mut details, 12, metadata_zone.as_bytes());
            proto_bytes_field(&mut details, 19, b"ES");
            proto_bytes_field(&mut details, 20, b"IND");

            let mut response = Vec::new();
            proto_varint_field(&mut response, 1, request_id);
            proto_bytes_field(&mut response, 2, &contract);
            proto_bytes_field(&mut response, 3, &details);
            socket
                .write_all(&proto_frame(210, &response))
                .await
                .unwrap();

            let mut end = Vec::new();
            proto_varint_field(&mut end, 1, request_id);
            socket.write_all(&proto_frame(252, &end)).await.unwrap();
            assert!(read_ib_frame(&mut socket).await.is_none());
        };
        let query = async {
            let client = ibapi::Client::connect(&address, 7).await.unwrap();
            let provider = InteractiveBrokersInstrumentProvider::new(
                InteractiveBrokersInstrumentProviderConfig::default(),
            )
            .unwrap();
            let contract = Contract {
                contract_id: 515_416_632,
                ..Default::default()
            };
            let instrument = provider
                .get_instrument(&client, &contract)
                .await
                .unwrap()
                .unwrap();
            client.disconnect().await;
            let details = provider
                .instrument_id_to_ib_contract_details(&instrument.id())
                .unwrap();
            (instrument, details)
        };

        let ((instrument, details), ()) =
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                tokio::join!(query, server)
            })
            .await
            .unwrap();
        (instrument, details)
    }

    #[rstest]
    #[case::central("20261218", "08:30:00", "US/Central", "2026-12-18T14:30:00Z")]
    #[case::dashed_zone("20261214", "15:16:00", "Etc/GMT-4", "2026-12-14T11:16:00Z")]
    #[case::spaced_central("20261214", "15:16:00", "US/Central", "2026-12-14T21:16:00Z")]
    #[case::utc_metadata("20261214", "15:16:00", "UTC", "2026-12-14T15:16:00Z")]
    #[case::no_zone_metadata("20261214", "15:16:00", "", "2026-12-14T15:16:00Z")]
    fn test_parse_future_stores_expiry_date_and_uses_last_trade_time(
        #[case] date: &str,
        #[case] time: &str,
        #[case] timezone: &str,
        #[case] expected: &str,
    ) {
        let instrument_id = InstrumentId::from("ESZ6.CME");
        let details = ContractDetails {
            contract: Contract {
                symbol: Symbol::from("ES"),
                security_type: Some(SecurityType::Future),
                last_trade_date_or_contract_month: Some(date.parse().unwrap()),
                exchange: Exchange::from("CME"),
                currency: Currency::from("USD"),
                local_symbol: String::from("ESZ6"),
                multiplier: Some(50.0),
                ..Default::default()
            },
            min_tick: 0.25,
            underlying_symbol: String::from("ES"),
            underlying_security_type: Some(SecurityType::Index),
            time_zone_id: timezone.to_string(),
            last_trade_time: time.to_string(),
            ..Default::default()
        };
        let instrument =
            parse_ib_contract_to_instrument(&details, instrument_id, FuturesYearDigits::DEFAULT)
                .unwrap();

        let expected = expected.parse::<jiff::Timestamp>().unwrap();
        assert_eq!(
            instrument.expiration_ns().unwrap().as_u64(),
            u64::try_from(expected.as_nanosecond()).unwrap()
        );
        let InstrumentAny::FuturesContract(future) = instrument else {
            panic!("expected futures contract");
        };
        let info = future.info.unwrap();
        assert_eq!(
            info.get("contract")
                .and_then(|contract| contract.get("lastTradeDateOrContractMonth")),
            Some(&serde_json::Value::from(date))
        );
    }

    #[rstest]
    #[case::dashed_utc("20261214-15:16:00", "2026-12-14T15:16:00Z")]
    #[case::dashed_zone("20261214 15:16:00 Etc/GMT-4", "2026-12-14T11:16:00Z")]
    #[case::spaced_central("20261214 15:16:00 US/Central", "2026-12-14T21:16:00Z")]
    fn test_expiry_timestring_with_explicit_time(#[case] expiry: &str, #[case] expected: &str) {
        let expiry = expiry_timestring_to_unix_nanos(expiry, None).unwrap();
        let expected = expected.parse::<jiff::Timestamp>().unwrap();

        assert_eq!(
            expiry.as_u64(),
            u64::try_from(expected.as_nanosecond()).unwrap()
        );
    }

    // AAPL 20261127 weekly requested on CBOE, as IB sends it: the New York last trade time
    // under CBOE's zone
    #[rstest]
    #[case::cboe("US/Central", "2026-11-27T18:15:00Z")]
    #[case::pse("US/Pacific", "2026-11-27T18:15:00Z")]
    #[case::smart("US/Eastern", "2026-11-27T18:15:00Z")]
    fn test_expiry_of_us_equity_option_is_new_york_last_trade_time(
        #[case] time_zone_id: &str,
        #[case] expected: &str,
    ) {
        let details = ContractDetails {
            contract: Contract {
                symbol: Symbol::from("AAPL"),
                security_type: Some(SecurityType::Option),
                exchange: Exchange::from("CBOE"),
                last_trade_date_or_contract_month: "20261127".parse().ok(),
                ..Default::default()
            },
            underlying_security_type: Some(SecurityType::Stock),
            last_trade_time: String::from("13:15:00"),
            time_zone_id: time_zone_id.to_string(),
            ..Default::default()
        };

        let expiration = expiry_timestring_to_unix_nanos("20261127", Some(&details)).unwrap();

        let expected = expected.parse::<jiff::Timestamp>().unwrap();
        assert_eq!(
            expiration.as_u64(),
            u64::try_from(expected.as_nanosecond()).unwrap()
        );
    }

    // Tag 4 of a stock option under each gateway date setting. On CBOE the New York time 16:15
    // comes labeled US/Central, and TWS converts from that label, so the UTC and operator
    // renderings carry the label's one-hour error. The December cases are as TWS sent them; the
    // July cases apply the same conversion in summer time. Non-US exchanges label their own time
    // with their own zone (VOD on ICEEU)
    #[rstest]
    #[case::smart_instrument_zone(
        "US/Eastern",
        "20261218 16:15:00 US/Eastern",
        "2026-12-18T21:15:00Z"
    )]
    #[case::smart_utc("US/Eastern", "20261218-21:15:00", "2026-12-18T21:15:00Z")]
    #[case::smart_operator_zone(
        "US/Eastern",
        "20261218 21:15:00 Europe/London",
        "2026-12-18T21:15:00Z"
    )]
    #[case::cboe_instrument_zone(
        "US/Central",
        "20261218 16:15:00 US/Central",
        "2026-12-18T21:15:00Z"
    )]
    #[case::cboe_utc("US/Central", "20261218-22:15:00", "2026-12-18T21:15:00Z")]
    #[case::cboe_operator_zone(
        "US/Central",
        "20261218 17:15:00 America/New_York",
        "2026-12-18T21:15:00Z"
    )]
    #[case::summer_smart_utc("US/Eastern", "20260717-20:15:00", "2026-07-17T20:15:00Z")]
    #[case::summer_cboe_instrument_zone(
        "US/Central",
        "20260717 16:15:00 US/Central",
        "2026-07-17T20:15:00Z"
    )]
    #[case::summer_cboe_utc("US/Central", "20260717-21:15:00", "2026-07-17T20:15:00Z")]
    #[case::summer_cboe_operator_zone(
        "US/Central",
        "20260717 17:15:00 America/New_York",
        "2026-07-17T20:15:00Z"
    )]
    #[case::iceeu_instrument_zone("GB-Eire", "20261218 16:30:00 GB-Eire", "2026-12-18T16:30:00Z")]
    #[case::iceeu_utc("GB-Eire", "20261218-16:30:00", "2026-12-18T16:30:00Z")]
    #[case::iceeu_operator_zone(
        "GB-Eire",
        "20261218 11:30:00 America/New_York",
        "2026-12-18T16:30:00Z"
    )]
    fn test_expiry_of_stock_option_with_explicit_last_trade_zone(
        #[case] time_zone_id: &str,
        #[case] tag_4: &str,
        #[case] expected: &str,
    ) {
        let last_trade = ibapi::WireTime::parse(tag_4);
        let expiry = &tag_4[..8];
        // The time ibapi splits from tag 4 into `last_trade_time`
        let last_trade_time = tag_4[9..17].to_string();
        let details = ContractDetails {
            contract: Contract {
                security_type: Some(SecurityType::Option),
                last_trade_date_or_contract_month: expiry.parse().ok(),
                ..Default::default()
            },
            underlying_security_type: Some(SecurityType::Stock),
            last_trade_time,
            time_zone_id: time_zone_id.to_string(),
            ..Default::default()
        };

        let expiration = expiry_with_last_trade_zone(
            expiry,
            Some(&details),
            last_trade_zone(last_trade.as_ref()),
        )
        .unwrap();

        let expected = expected.parse::<jiff::Timestamp>().unwrap();
        assert_eq!(
            expiration.as_u64(),
            u64::try_from(expected.as_nanosecond()).unwrap()
        );
    }

    // Zone names depend on the gateway host, and a Windows host names its zone with spaces. The
    // wall clock of an unresolved zone has no known instant, so the instrument fails to load
    #[rstest]
    #[case::future(
        SecurityType::Future,
        None,
        "Failed to parse futures expiry '20261218'"
    )]
    #[case::us_stock_option(
        SecurityType::Option,
        Some(SecurityType::Stock),
        "Failed to parse option expiry '20261218'"
    )]
    fn test_parse_contract_with_unknown_last_trade_zone_fails(
        #[case] security_type: SecurityType,
        #[case] underlying_security_type: Option<SecurityType>,
        #[case] context: &str,
    ) {
        let details = ContractDetails {
            contract: Contract {
                security_type: Some(security_type),
                last_trade_date_or_contract_month: "20261218".parse().ok(),
                exchange: Exchange::from("CBOE"),
                currency: Currency::from("USD"),
                ..Default::default()
            },
            underlying_security_type,
            time_zone_id: String::from("US/Central"),
            last_trade_time: String::from("08:30:00"),
            min_tick: 0.01,
            ..Default::default()
        };

        let result = parse_ib_contract_with_last_trade_zone(
            &details,
            Some("Central Standard Time"),
            InstrumentId::from("TEST.CBOE"),
            FuturesYearDigits::DEFAULT,
        );

        assert_eq!(
            format!("{:#}", result.unwrap_err()),
            format!(
                "{context}: Unknown IB contract timezone 'Central Standard Time' for expiry 20261218: failed to find time zone `Central Standard Time` in time zone database"
            )
        );
    }

    #[rstest]
    fn test_parse_future_rejects_missing_expiry() {
        let details = ContractDetails {
            contract: Contract {
                symbol: Symbol::from("ES"),
                security_type: Some(SecurityType::Future),
                exchange: Exchange::from("CME"),
                currency: Currency::from("USD"),
                local_symbol: String::from("ESZ6"),
                ..Default::default()
            },
            min_tick: 0.25,
            ..Default::default()
        };

        let result = parse_ib_contract_to_instrument(
            &details,
            InstrumentId::from("ESZ6.CME"),
            FuturesYearDigits::DEFAULT,
        );

        assert_eq!(
            result.unwrap_err().to_string(),
            "Failed to parse futures expiry ''"
        );
    }

    #[rstest]
    fn test_parse_option_contract_prefixes_index_underlying() {
        let details = ContractDetails {
            contract: Contract {
                symbol: Symbol::from("SPXW"),
                security_type: Some(SecurityType::Option),
                exchange: Exchange::from("SMART"),
                currency: Currency::from("USD"),
                local_symbol: "SPXW  260313P06630000".to_string(),
                last_trade_date_or_contract_month: "20260313".parse().ok(),
                right: Some(OptionRight::Put),
                strike: Some(6630.0),
                multiplier: Some(100.0),
                ..Default::default()
            },
            min_tick: 0.05,
            underlying_symbol: "SPX".to_string(),
            underlying_security_type: Some(SecurityType::Index),
            ..Default::default()
        };

        let instrument_id = InstrumentId::new(
            NautilusSymbol::from("SPXW  260313P06630000"),
            Venue::from("SMART"),
        );

        let instrument =
            parse_ib_contract_to_instrument(&details, instrument_id, FuturesYearDigits::DEFAULT)
                .unwrap();

        let InstrumentAny::OptionContract(option) = instrument else {
            panic!("expected option contract");
        };

        assert_eq!(option.asset_class(), AssetClass::Index);
        assert_eq!(option.underlying(), Some(Ustr::from("^SPX")));
    }

    // Contract details without the underlying symbol cannot build an option or a future: the
    // contract fails with an error that names it instead of panicking the task that loads it
    #[rstest]
    #[case::option(SecurityType::Option, "SPXW  260313P06630000", "SMART", "option")]
    #[case::futures_option(SecurityType::FuturesOption, "OZCX6 C4630", "CBOT", "option")]
    #[case::future(SecurityType::Future, "ESH6", "CME", "future")]
    fn test_parse_derivative_without_underlying_fails(
        #[case] security_type: SecurityType,
        #[case] local_symbol: &str,
        #[case] exchange: &str,
        #[case] kind: &str,
    ) {
        let details = ContractDetails {
            contract: Contract {
                symbol: Symbol::from("SPXW"),
                security_type: Some(security_type),
                exchange: Exchange::from(exchange),
                currency: Currency::from("USD"),
                local_symbol: local_symbol.to_string(),
                last_trade_date_or_contract_month: "20260313".parse().ok(),
                right: Some(OptionRight::Put),
                strike: Some(6630.0),
                multiplier: Some(100.0),
                ..Default::default()
            },
            min_tick: 0.05,
            ..Default::default()
        };
        let instrument_id =
            InstrumentId::new(NautilusSymbol::from(local_symbol), Venue::from(exchange));

        let error =
            parse_ib_contract_to_instrument(&details, instrument_id, FuturesYearDigits::DEFAULT)
                .unwrap_err();

        assert_eq!(
            error.to_string(),
            format!("Failed to build IB {kind} {instrument_id}")
        );
    }

    #[rstest]
    fn test_parse_contract_preserves_price_magnifier_in_info() {
        let details = ContractDetails {
            contract: Contract {
                symbol: Symbol::from("AAPL"),
                security_type: Some(SecurityType::Stock),
                exchange: Exchange::from("SMART"),
                primary_exchange: Exchange::from("NASDAQ"),
                currency: Currency::from("USD"),
                local_symbol: String::from("AAPL"),
                ..Default::default()
            },
            min_tick: 0.01,
            price_magnifier: 100,
            ..Default::default()
        };

        let instrument_id = InstrumentId::new(NautilusSymbol::from("AAPL"), Venue::from("XNAS"));

        let instrument =
            parse_ib_contract_to_instrument(&details, instrument_id, FuturesYearDigits::DEFAULT)
                .unwrap();

        let InstrumentAny::Equity(equity) = instrument else {
            panic!("expected equity");
        };

        assert_eq!(
            equity.info.unwrap().get("priceMagnifier"),
            Some(&serde_json::Value::from(100))
        );
    }

    // Paper TWS contract details: SEHK trades HSBC (5) in board lots of 400 and Tencent (700) in
    // lots of 100, TSE trades Toyota (7203) in lots of 100, and US stocks in fractions of a share
    #[rstest]
    #[case::sehk_hsbc("5", "SEHK", "HKD", Some(400.0), 400)]
    #[case::sehk_tencent("700", "SEHK", "HKD", Some(100.0), 100)]
    #[case::tse_toyota("7203", "TSEJ", "JPY", Some(100.0), 100)]
    #[case::us_fractional("AAPL", "NASDAQ", "USD", Some(0.0001), 100)]
    #[case::no_increment("AAPL", "NASDAQ", "USD", None, 100)]
    fn test_parse_equity_lot_size_is_ib_whole_share_size_increment(
        #[case] symbol: &str,
        #[case] exchange: &str,
        #[case] currency: &str,
        #[case] size_increment: Option<f64>,
        #[case] expected_lot_size: u64,
    ) {
        let details = ContractDetails {
            contract: Contract {
                symbol: Symbol::from(symbol),
                security_type: Some(SecurityType::Stock),
                exchange: Exchange::from(exchange),
                primary_exchange: Exchange::from(exchange),
                currency: Currency::from(currency),
                local_symbol: String::from(symbol),
                ..Default::default()
            },
            min_tick: 0.01,
            min_size: size_increment,
            size_increment,
            ..Default::default()
        };
        let instrument_id = InstrumentId::new(NautilusSymbol::from(symbol), Venue::from(exchange));

        let instrument =
            parse_ib_contract_to_instrument(&details, instrument_id, FuturesYearDigits::DEFAULT)
                .unwrap();

        assert_eq!(
            instrument.lot_size(),
            Some(Quantity::new(expected_lot_size as f64, 0))
        );
    }

    #[rstest]
    fn test_parse_contract_preserves_order_types_in_info() {
        let details = ContractDetails {
            contract: Contract {
                symbol: Symbol::from("AAPL"),
                security_type: Some(SecurityType::Stock),
                exchange: Exchange::from("SMART"),
                primary_exchange: Exchange::from("NASDAQ"),
                currency: Currency::from("USD"),
                local_symbol: String::from("AAPL"),
                ..Default::default()
            },
            min_tick: 0.01,
            order_types: vec![
                String::from("ALGO"),
                String::from("LMT"),
                String::from("MKT"),
            ],
            ..Default::default()
        };

        let instrument_id = InstrumentId::new(NautilusSymbol::from("AAPL"), Venue::from("XNAS"));

        let instrument =
            parse_ib_contract_to_instrument(&details, instrument_id, FuturesYearDigits::DEFAULT)
                .unwrap();

        let InstrumentAny::Equity(equity) = instrument else {
            panic!("expected equity");
        };

        assert_eq!(
            equity.info.unwrap().get("orderTypes"),
            Some(&serde_json::Value::from("ALGO,LMT,MKT"))
        );
    }

    #[rstest]
    #[case("100", 100.0)]
    #[case("", 1.0)]
    #[case("not-a-number", 1.0)]
    fn test_parse_contract_multiplier_uses_quantity_parser(
        #[case] multiplier: &str,
        #[case] expected: f64,
    ) {
        assert_eq!(
            parse_contract_multiplier(multiplier, 1.0),
            Quantity::new(expected, 0)
        );
    }

    #[rstest]
    fn test_parse_continuous_future_contract_uses_symbol_as_raw_symbol() {
        let details = ContractDetails {
            contract: Contract {
                symbol: Symbol::from("ES"),
                security_type: Some(SecurityType::ContinuousFuture),
                exchange: Exchange::from("CME"),
                currency: Currency::from("USD"),
                local_symbol: String::new(),
                multiplier: Some(50.0),
                ..Default::default()
            },
            min_tick: 0.25,
            underlying_symbol: "ES".to_string(),
            underlying_security_type: Some(SecurityType::Index),
            ..Default::default()
        };

        let instrument_id = InstrumentId::new(NautilusSymbol::from("ES"), Venue::from("CME"));

        let instrument =
            parse_ib_contract_to_instrument(&details, instrument_id, FuturesYearDigits::DEFAULT)
                .unwrap();

        let InstrumentAny::FuturesContract(future) = instrument else {
            panic!("expected futures contract");
        };

        assert_eq!(future.raw_symbol().as_str(), "ES");
    }

    #[rstest]
    fn test_parse_option_spread_uses_minimum_leg_tick() {
        let leg1 = ContractDetails {
            contract: Contract {
                symbol: Symbol::from("SPY"),
                security_type: Some(SecurityType::Option),
                last_trade_date_or_contract_month: Some("20260120".parse().unwrap()),
                exchange: Exchange::from("SMART"),
                currency: Currency::from("USD"),
                local_symbol: "SPY   260120C00400000".to_string(),
                multiplier: Some(100.0),
                ..Default::default()
            },
            min_tick: 0.05,
            underlying_symbol: "SPY".to_string(),
            ..Default::default()
        };

        let leg2 = ContractDetails {
            contract: Contract {
                symbol: Symbol::from("SPY"),
                security_type: Some(SecurityType::Option),
                last_trade_date_or_contract_month: Some("20260120".parse().unwrap()),
                exchange: Exchange::from("SMART"),
                currency: Currency::from("USD"),
                local_symbol: "SPY   260120C00410000".to_string(),
                multiplier: Some(100.0),
                ..Default::default()
            },
            min_tick: 0.01,
            underlying_symbol: "SPY".to_string(),
            ..Default::default()
        };

        let instrument_id =
            InstrumentId::from("(1)SPY   260120C00400000_((-1))SPY   260120C00410000.OPRA");

        let spread = parse_option_spread_instrument_id(
            instrument_id,
            &[(&leg1, None), (&leg2, None)],
            None,
            None,
        )
        .unwrap();

        assert_eq!(spread.price_precision(), 2);
        assert_eq!(spread.price_increment(), Price::from("0.01"));
    }

    #[rstest]
    #[case::futures(SecurityType::Future)]
    #[case::options(SecurityType::FuturesOption)]
    fn test_regression_calendar_spread_expires_at_first_leg_last_trade(
        #[case] security_type: SecurityType,
    ) {
        let calendar_leg = |local_symbol: &str, expiry: &str| ContractDetails {
            contract: Contract {
                symbol: Symbol::from("ES"),
                local_symbol: local_symbol.to_string(),
                security_type: Some(security_type.clone()),
                last_trade_date_or_contract_month: Some(expiry.parse().unwrap()),
                exchange: Exchange::from("CME"),
                currency: Currency::from("USD"),
                multiplier: Some(50.0),
                ..Default::default()
            },
            min_tick: 0.25,
            time_zone_id: "US/Central".to_string(),
            last_trade_time: "08:30:00".to_string(),
            ..Default::default()
        };
        let december = calendar_leg("ESZ6", "20261218");
        let march = calendar_leg("ESH7", "20270319");
        let id = InstrumentId::from("(1)ESH7_(-1)ESZ6.XCME");
        let spread =
            parse_spread_instrument_any(id, &[(&march, None), (&december, None)], None, None)
                .unwrap();
        let expiration =
            UnixNanos::from("2026-12-18T14:30:00Z".parse::<jiff::Timestamp>().unwrap());
        let activation =
            UnixNanos::from("2026-09-19T14:30:00Z".parse::<jiff::Timestamp>().unwrap());
        let before_expiration = UnixNanos::from(expiration.as_u64() - 1);
        let mut published = Vec::new();

        for ts in [before_expiration, expiration] {
            let clock = Rc::new(RefCell::new(VirtualClock::new()));
            clock.borrow_mut().advance_time(ts, true);
            let cache = Rc::new(RefCell::new(Cache::default()));
            let mut engine = OrderMatchingEngine::new(
                spread.clone(),
                1,
                FillModelHandle::default(),
                FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
                BookType::L1_MBP,
                OmsType::Netting,
                AccountType::Margin,
                clock,
                cache.clone(),
                OrderMatchingEngineConfig::default(),
            );
            let events = Rc::new(RefCell::new(Vec::new()));
            let received = events.clone();
            engine.set_event_handler(Rc::new(move |event| received.borrow_mut().push(event)));
            let mut order = OrderTestBuilder::new(OrderType::Limit)
                .instrument_id(id)
                .side(OrderSide::Buy)
                .quantity(Quantity::from(1))
                .price(Price::from("1.00"))
                .submit(true)
                .build();
            cache
                .borrow_mut()
                .add_order(order.clone(), None, None, false)
                .unwrap();
            engine.process_order(&mut order, AccountId::from("XCME-001"));
            published.extend(std::mem::take(&mut *events.borrow_mut()));
        }

        assert_eq!(spread.activation_ns(), Some(activation));
        assert_eq!(spread.expiration_ns(), Some(expiration));
        let [
            OrderEventAny::Accepted(accepted),
            OrderEventAny::Rejected(rejected),
        ] = published.as_slice()
        else {
            panic!("Expected acceptance before expiry and rejection at expiry, was {published:?}");
        };
        assert_eq!(accepted.ts_event, before_expiration);
        assert_eq!(rejected.ts_event, expiration);
        assert_eq!(
            rejected.reason.as_str(),
            format!("Contract {id} has expired, expiration {expiration}")
        );
    }

    fn zc_future_details() -> ContractDetails {
        ContractDetails {
            contract: Contract {
                symbol: Symbol::from("ZC"),
                security_type: Some(SecurityType::Future),
                exchange: Exchange::from("CBOT"),
                currency: Currency::from("USD"),
                local_symbol: "ZCH7".to_string(),
                last_trade_date_or_contract_month: "20270312".parse().ok(),
                multiplier: Some(5000.0),
                ..Default::default()
            },
            min_tick: 0.0025,
            price_magnifier: 100,
            underlying_symbol: "ZC".to_string(),
            ..Default::default()
        }
    }

    #[rstest]
    fn test_parsed_magnified_future_keeps_price_increment() {
        let instrument = parse_ib_contract_to_instrument(
            &zc_future_details(),
            InstrumentId::from("ZCH7.CBOT"),
            FuturesYearDigits::DEFAULT,
        )
        .unwrap();

        assert_eq!(instrument.price_increment(), Price::from("0.0025"));
        assert_eq!(instrument.price_precision(), 4);
        assert_eq!(instrument.tick_scheme(), None);
    }

    #[rstest]
    fn test_parse_futures_option_contract_keeps_magnified_strike() {
        let details = ContractDetails {
            contract: Contract {
                symbol: Symbol::from("ZC"),
                security_type: Some(SecurityType::FuturesOption),
                exchange: Exchange::from("CBOT"),
                currency: Currency::from("USD"),
                local_symbol: "OZCX6 C4630".to_string(),
                last_trade_date_or_contract_month: "20261023".parse().ok(),
                right: Some(OptionRight::Call),
                strike: Some(4.63),
                multiplier: Some(5000.0),
                ..Default::default()
            },
            min_tick: 0.00125,
            price_magnifier: 100,
            underlying_symbol: "ZCZ6".to_string(),
            underlying_security_type: Some(SecurityType::Future),
            ..Default::default()
        };

        let instrument_id =
            InstrumentId::new(NautilusSymbol::from("OZCX6 C4630"), Venue::from("CBOT"));

        let instrument =
            parse_ib_contract_to_instrument(&details, instrument_id, FuturesYearDigits::DEFAULT)
                .unwrap();

        let InstrumentAny::OptionContract(option) = instrument else {
            panic!("expected option contract");
        };

        assert_eq!(option.strike_price, Price::from("4.63000"));
        assert_eq!(option.price_increment, Price::from("0.00125"));
        assert_eq!(option.price_precision, 5);
    }

    #[rstest]
    fn test_parse_future_contract_keeps_min_tick_with_price_magnifier() {
        let details = ContractDetails {
            contract: Contract {
                symbol: Symbol::from("ZC"),
                security_type: Some(SecurityType::Future),
                exchange: Exchange::from("CBOT"),
                currency: Currency::from("USD"),
                local_symbol: "ZCZ6".to_string(),
                last_trade_date_or_contract_month: "20261214".parse().ok(),
                multiplier: Some(5000.0),
                ..Default::default()
            },
            min_tick: 0.0025,
            price_magnifier: 100,
            underlying_symbol: "ZC".to_string(),
            ..Default::default()
        };

        let instrument_id = InstrumentId::new(NautilusSymbol::from("ZCZ6"), Venue::from("CBOT"));

        let instrument =
            parse_ib_contract_to_instrument(&details, instrument_id, FuturesYearDigits::DEFAULT)
                .unwrap();

        let InstrumentAny::FuturesContract(future) = instrument else {
            panic!("expected futures contract");
        };

        assert_eq!(future.price_increment, Price::from("0.0025"));
        assert_eq!(future.price_precision, 4);
        assert_eq!(future.multiplier, Quantity::from(5000));
    }

    // A futures option names its underlying as the future's ID: in futures form with two-digit
    // years, also for HKFE options whose IDs are local symbols, and otherwise as IB's local
    // symbol, which carries two year digits for an SGX future
    #[rstest]
    #[case(
        "EW1F26 P5000.XCME",
        "ESZ6",
        "20251231",
        FuturesYearDigits::Two,
        "ESZ26"
    )]
    #[case(
        "EW1F30 P5000.XCME",
        "ESH0",
        "20291231",
        FuturesYearDigits::Two,
        "ESH30"
    )]
    #[case("EW1F6 P5000.XCME", "ESZ6", "20251231", FuturesYearDigits::One, "ESZ6")]
    #[case(
        "PHS22000L6.HKFE",
        "HSIZ6",
        "20261218",
        FuturesYearDigits::Two,
        "HSIZ26"
    )]
    #[case(
        "PHS22000L6.HKFE",
        "HSIZ6",
        "20261218",
        FuturesYearDigits::One,
        "HSIZ6"
    )]
    #[case(
        "CNZ26 C12000.SGX",
        "CNZ26",
        "20261230",
        FuturesYearDigits::One,
        "CNZ26"
    )]
    fn test_futures_option_uses_actual_underlying(
        #[case] instrument_id: InstrumentId,
        #[case] underlying: &str,
        #[case] expiry: &str,
        #[case] futures_year_digits: FuturesYearDigits,
        #[case] expected: &str,
    ) {
        let details = ContractDetails {
            contract: Contract {
                symbol: Symbol::from("ES"),
                security_type: Some(SecurityType::FuturesOption),
                currency: Currency::from("USD"),
                local_symbol: "EW1F6 P5000".to_string(),
                last_trade_date_or_contract_month: expiry.parse().ok(),
                right: Some(OptionRight::Put),
                strike: Some(5000.0),
                multiplier: Some(50.0),
                ..Default::default()
            },
            min_tick: 0.25,
            underlying_symbol: underlying.to_string(),
            underlying_security_type: Some(SecurityType::Future),
            ..Default::default()
        };

        let InstrumentAny::OptionContract(option) =
            parse_ib_contract_to_instrument(&details, instrument_id, futures_year_digits).unwrap()
        else {
            panic!("expected option contract");
        };

        assert_eq!(option.underlying(), Some(Ustr::from(expected)));
        assert_eq!(option.id(), instrument_id);
        assert_eq!(option.raw_symbol(), NautilusSymbol::from("EW1F6 P5000"));
    }
}
