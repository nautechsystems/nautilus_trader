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

//! Instrument parsing utilities for converting IB `ContractDetails` to Nautilus instruments.

use std::str::FromStr;

use anyhow::Context;
use ibapi::contracts::SecurityType;
use indexmap::IndexMap;
use jiff::{
    Timestamp,
    civil::DateTime,
    tz::{AmbiguousOffset, Offset},
};
use nautilus_core::{
    DurationNanos, UnixNanos, datetime::get_timezone, time::get_atomic_clock_realtime,
};
use nautilus_model::{
    enums::AssetClass,
    identifiers::{
        InstrumentId, Symbol,
        futures::{format_futures_symbol, parse_futures_symbol, resolve_futures_year_from_expiry},
    },
    instruments::{
        Cfd, Commodity, CurrencyPair, Equity, FuturesContract, FuturesSpread, IndexInstrument,
        InstrumentAny, OptionContract, OptionSpread,
    },
    types::{Currency, Price, Quantity},
};
use rust_decimal::Decimal;
use ustr::Ustr;

use crate::common::{
    contract_to_json_value,
    enums::{IbOptionRight, IbSecurityType},
};

const NINETY_DAYS: DurationNanos = DurationNanos::from_days(90);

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

/// Moves the last trade time and zone that follow the date in `lastTradeDateOrContractMonth`
/// (`20261218 08:30:00 US/Central`) to `last_trade_time` (`08:30:00 US/Central`), leaving the
/// date alone in the contract.
///
/// IB Gateway 10.51 sends that form over protobuf, ibapi keeps it whole for every contract but a
/// bond, and IB refuses it when the contract is sent back in a request (error 10372). IB's own
/// API client moves only the time; the zone moves with it because the contract's `time_zone_id`
/// may be empty or differ from it, and the expiration must stay the instant IB stated.
///
/// With the API setting "UTC format", IB sends `20261214-15:16:00` instead: the time after the
/// dash is in UTC, so `last_trade_time` becomes `15:16:00 UTC`.
pub(crate) fn split_last_trade_date(details: &mut ibapi::contracts::ContractDetails) {
    if let Some(time_and_zone) = trim_last_trade_date(&mut details.contract) {
        details.last_trade_time = time_and_zone;
    }
}

/// Cuts `lastTradeDateOrContractMonth` to its date, returning the time and zone that followed
/// it (see [`split_last_trade_date`]).
pub(crate) fn trim_last_trade_date(contract: &mut ibapi::contracts::Contract) -> Option<String> {
    // ibapi reads a bond's maturity, time and zone from the value and keeps it whole, as IB's
    // own client does
    if contract.security_type == SecurityType::Bond {
        return None;
    }

    let expiry = &contract.last_trade_date_or_contract_month;
    let (date, time_and_zone) = if let Some((date, time)) = split_utc_expiry(expiry) {
        (date.to_string(), format!("{time} UTC"))
    } else {
        let mut parts = expiry.split_whitespace();
        let date = parts.next()?.to_string();
        (date, parts.collect::<Vec<_>>().join(" "))
    };

    if time_and_zone.is_empty() {
        return None;
    }
    contract.last_trade_date_or_contract_month = date;

    Some(time_and_zone)
}

// Splits IB's "UTC format" `YYYYMMDD-hh:mm:ss` at the dash right after the date, so a dash in a
// zone name (`Etc/GMT-4`) is never taken for it
fn split_utc_expiry(expiry: &str) -> Option<(&str, &str)> {
    let (date, time) = expiry.split_once('-')?;
    (date.len() == 8 && date.bytes().all(|byte| byte.is_ascii_digit())).then_some((date, time))
}

/// Convert timestamp string to `UnixNanos`.
///
/// Handles formats like "20230101", "20230101 00:00:00 UTC" or "20230101-00:00:00", the last
/// being IB's "UTC format", always in UTC. A date alone takes its time
/// from the `last_trade_time` of `details` if it holds one, otherwise from its trading session.
/// A time without a zone is in the contract's `time_zone_id`, or in UTC if that is empty.
///
/// # Errors
///
/// Returns an error if the timestamp cannot be parsed.
pub fn expiry_timestring_to_unix_nanos(
    expiry: &str,
    details: Option<&ibapi::contracts::ContractDetails>,
) -> anyhow::Result<UnixNanos> {
    if expiry.is_empty() {
        anyhow::bail!("Empty expiry string");
    }

    let contract_timezone = details
        .map(|details| details.time_zone_id.as_str())
        .filter(|timezone| !timezone.is_empty())
        .unwrap_or("UTC");
    let last_trade_time = details
        .map(|details| details.last_trade_time.as_str())
        .filter(|time| !time.is_empty());

    let (date, time, timezone) = if expiry.len() == 8
        && let Some(last_trade_time) = last_trade_time
    {
        let (time, timezone) = read_time_and_zone(
            last_trade_time.split_whitespace(),
            contract_timezone,
            last_trade_time,
        )?;
        (expiry, time.to_string(), timezone)
    } else if expiry.len() == 8 {
        let session_end = details.and_then(|details| {
            details
                .trading_hours
                .iter()
                .find(|session| session.starts_with(expiry))
                .and_then(|session| session.split_once('-'))
                .map(|(_, end)| end)
        });

        let (date, time) = match session_end {
            Some(end) => end.split_once(':').unwrap_or((expiry, end)),
            // IB lists only the coming week of sessions, so a later expiry takes the
            // closing time of the last listed session
            None => (
                expiry,
                details.and_then(last_session_close).unwrap_or("0000"),
            ),
        };

        let time = match time.len() {
            4 => format!("{}:{}:00", &time[0..2], &time[2..4]),
            _ => anyhow::bail!("Invalid expiry session end '{time}' for {expiry}"),
        };

        (date, time, contract_timezone)
    } else if let Some((date, time)) = split_utc_expiry(expiry) {
        (date, time.to_string(), "UTC")
    } else {
        let mut parts = expiry.split_whitespace();
        let date = parts.next().context("Expiry timestamp is missing a date")?;
        let (time, timezone) = read_time_and_zone(parts, contract_timezone, expiry)?;

        (date, time.to_string(), timezone)
    };

    let datetime = DateTime::strptime("%Y%m%d %H:%M:%S", format!("{date} {time}"))
        .with_context(|| format!("Invalid expiry timestamp: {expiry}"))?;
    let timestamp = localize_expiry(datetime, timezone, expiry)?;
    let nanos = u64::try_from(timestamp.as_nanosecond())
        .with_context(|| format!("Expiry timestamp precedes the Unix epoch: {expiry}"))?;
    Ok(UnixNanos::new(nanos))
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

// Returns the `HHMM` closing time of the last listed trading session that is not closed
fn last_session_close(details: &ibapi::contracts::ContractDetails) -> Option<&str> {
    details.trading_hours.iter().rev().find_map(|session| {
        let (_, end) = session.rsplit_once('-')?;
        let close = end.rsplit_once(':').map_or(end, |(_, time)| time);
        (close.len() == 4 && close.bytes().all(|byte| byte.is_ascii_digit())).then_some(close)
    })
}

fn localize_expiry(datetime: DateTime, timezone: &str, expiry: &str) -> anyhow::Result<Timestamp> {
    if timezone.eq_ignore_ascii_case("UTC") || timezone.eq_ignore_ascii_case("Z") {
        return Ok(Offset::UTC.to_timestamp(datetime)?);
    }

    let zone = get_timezone(timezone).with_context(|| {
        format!("Unknown IB contract timezone '{timezone}' for expiry {expiry}")
    })?;

    let ambiguous = zone.to_ambiguous_timestamp(datetime);
    match ambiguous.offset() {
        AmbiguousOffset::Unambiguous { .. } => Ok(ambiguous.unambiguous()?),
        AmbiguousOffset::Fold { .. } => Ok(ambiguous.earlier()?),
        AmbiguousOffset::Gap { .. } => {
            anyhow::bail!("Expiry {expiry} does not exist in timezone '{timezone}'")
        }
    }
}

/// Parse an IB `ContractDetails` to a Nautilus instrument.
///
/// # Errors
///
/// Returns an error if parsing fails.
pub fn parse_ib_contract_to_instrument(
    details: &ibapi::contracts::ContractDetails,
    instrument_id: InstrumentId,
) -> anyhow::Result<InstrumentAny> {
    let sec_type = &details.contract.security_type;
    match sec_type {
        SecurityType::Stock => parse_equity_contract(details, instrument_id),
        SecurityType::ForexPair => parse_forex_contract(details, instrument_id),
        SecurityType::Crypto => parse_crypto_contract(details, instrument_id),
        SecurityType::Future | SecurityType::ContinuousFuture => {
            parse_futures_contract(details, instrument_id)
        }
        SecurityType::Option => parse_option_contract(details, instrument_id),
        SecurityType::FuturesOption => parse_option_contract(details, instrument_id), // FOP uses same parsing as OPT
        SecurityType::Index => parse_index_contract(details, instrument_id),
        SecurityType::CFD => parse_cfd_contract(details, instrument_id),
        SecurityType::Commodity => parse_commodity_contract(details, instrument_id),
        SecurityType::Bond => parse_bond_contract(details, instrument_id),
        _ => anyhow::bail!("Unsupported security type: {sec_type:?}"),
    }
}

fn ib_contract_info(details: &ibapi::contracts::ContractDetails) -> nautilus_core::Params {
    let mut info = ib_contract_info_for_contract(&details.contract);
    info.insert(
        "priceMagnifier".to_string(),
        serde_json::Value::from(details.price_magnifier),
    );
    info.insert(
        "orderTypes".to_string(),
        serde_json::Value::from(details.order_types.join(",")),
    );
    nautilus_core::Params::new(info)
}

fn ib_contract_info_for_contract(
    contract: &ibapi::contracts::Contract,
) -> IndexMap<String, serde_json::Value> {
    IndexMap::from([("contract".to_string(), contract_to_json_value(contract))])
}

fn sec_type_to_asset_class(sec_type: &str) -> AssetClass {
    match IbSecurityType::from_str(sec_type).ok() {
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
        // Standard lot size for stocks
        .lot_size(Quantity::new(100.0, 0))
        .info(ib_contract_info(details))
        .ts_event(timestamp)
        .ts_init(timestamp)
        .build()?;

    Ok(InstrumentAny::from(instrument))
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

fn parse_contract_multiplier(multiplier: &str, default: f64) -> Quantity {
    if multiplier.is_empty() {
        return Quantity::new(default, 0);
    }

    Quantity::from_str(multiplier).unwrap_or_else(|e| {
        tracing::warn!(
            "Failed to parse IB contract multiplier '{multiplier}', using default {default}: {e}"
        );
        Quantity::new(default, 0)
    })
}

/// Parse futures contract (FUT).
fn parse_futures_contract(
    details: &ibapi::contracts::ContractDetails,
    instrument_id: InstrumentId,
) -> anyhow::Result<InstrumentAny> {
    let price_precision = tick_size_to_precision(details.min_tick);
    let timestamp = get_atomic_clock_realtime().get_time_ns();

    let expiry = &details.contract.last_trade_date_or_contract_month;

    let expiration_ns = match expiry_timestring_to_unix_nanos(expiry, Some(details)) {
        Ok(expiration_ns) => expiration_ns,
        // Continuous futures can report contract details without a last-trade date.
        Err(e)
            if matches!(
                details.contract.security_type,
                SecurityType::ContinuousFuture
            ) =>
        {
            tracing::warn!(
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

    let multiplier = parse_contract_multiplier(&details.contract.multiplier, 1.0);
    let raw_symbol = if matches!(
        details.contract.security_type,
        SecurityType::ContinuousFuture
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
            details.under_security_type.as_str(),
        ))
        .underlying(Ustr::from(details.under_symbol.as_str()))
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
        .build()?;

    Ok(InstrumentAny::from(instrument))
}

/// Parse option contract (OPT).
fn parse_option_contract(
    details: &ibapi::contracts::ContractDetails,
    instrument_id: InstrumentId,
) -> anyhow::Result<InstrumentAny> {
    let price_precision = tick_size_to_precision(details.min_tick);
    let timestamp = get_atomic_clock_realtime().get_time_ns();

    let expiry = &details.contract.last_trade_date_or_contract_month;
    let expiration_ns = expiry_timestring_to_unix_nanos(expiry, Some(details))
        .with_context(|| format!("Failed to parse option expiry '{expiry}'"))?;

    let activation_ns = activation_from_expiration(expiration_ns);

    // Parse option kind (CALL or PUT)
    let option_kind = details
        .contract
        .right
        .map(|right| IbOptionRight::from_str(right.as_str()))
        .transpose()?
        .context("Option contract missing right")?
        .option_kind();

    let multiplier = parse_contract_multiplier(&details.contract.multiplier, 100.0);
    let asset_class = sec_type_to_asset_class(details.under_security_type.as_str());

    // IB reports a magnified contract's strike in the same sub-unit as its market data
    let strike = details.contract.strike / f64::from(details.price_magnifier.max(1));

    let underlying =
        if details.under_security_type == "IND" && !details.under_symbol.starts_with('^') {
            format!("^{}", details.under_symbol)
        } else if details.under_security_type == "FUT" {
            let option_code = instrument_id
                .symbol
                .as_str()
                .split_once(' ')
                .map(|(code, _)| code);
            let digits = option_code
                .and_then(parse_futures_symbol)
                .map(|parsed| parsed.year_digits.len());

            if digits == Some(2) {
                parse_futures_symbol(&details.under_symbol)
                    .and_then(|parsed| {
                        let year = resolve_futures_year_from_expiry(
                            parsed.year_digits,
                            expiry.get(..4)?.parse::<i32>().ok()?,
                        )?;
                        format_futures_symbol(parsed.root, parsed.month_code, year, 2)
                    })
                    .unwrap_or_else(|| details.under_symbol.clone())
            } else {
                details.under_symbol.clone()
            }
        } else {
            details.under_symbol.clone()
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
        .build()?;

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

#[cfg(test)]
#[allow(
    clippy::items_after_test_module,
    reason = "private parser tests remain beside the contract helpers they exercise"
)]
mod tests {
    use ibapi::contracts::{
        Contract, ContractDetails, Currency, Exchange, OptionRight, SecurityType, Symbol,
    };
    use nautilus_model::{
        enums::AssetClass,
        identifiers::{InstrumentId, Symbol as NautilusSymbol, Venue},
        instruments::{Instrument, InstrumentAny},
        types::{Price, Quantity},
    };
    use rstest::rstest;
    use ustr::Ustr;

    use super::{
        expiry_timestring_to_unix_nanos, parse_contract_multiplier,
        parse_ib_contract_to_instrument, parse_option_spread_instrument_id, split_last_trade_date,
    };

    fn es_future_details(expiry: &str) -> ContractDetails {
        ContractDetails {
            contract: Contract {
                symbol: Symbol::from("ES"),
                security_type: SecurityType::Future,
                exchange: Exchange::from("CME"),
                currency: Currency::from("USD"),
                local_symbol: String::from("ESZ6"),
                last_trade_date_or_contract_month: expiry.to_string(),
                multiplier: "50".to_string(),
                ..Default::default()
            },
            min_tick: 0.25,
            under_symbol: String::from("ES"),
            under_security_type: String::from("IND"),
            time_zone_id: String::from("US/Central"),
            ..Default::default()
        }
    }

    #[rstest]
    fn test_parse_crypto_contract_creates_spot_currency_pair() {
        let details = ContractDetails {
            contract: Contract {
                symbol: Symbol::from("BTC"),
                security_type: SecurityType::Crypto,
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

        let instrument = parse_ib_contract_to_instrument(&details, instrument_id).unwrap();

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
    #[case::only_closed_sessions(vec!["20261001:CLOSED"], "2026-10-30T04:00:00Z")]
    #[case::no_sessions(vec![], "2026-10-30T04:00:00Z")]
    fn test_expiry_beyond_listed_sessions_uses_last_session_close(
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
    fn test_expiry_date_takes_last_trade_time_over_session() {
        let details = ContractDetails {
            time_zone_id: String::from("US/Central"),
            last_trade_time: String::from("08:30:00"),
            trading_hours: vec![String::from("20261218:1700-20261219:1600")],
            ..Default::default()
        };

        let expiry = expiry_timestring_to_unix_nanos("20261218", Some(&details)).unwrap();
        let expected = "2026-12-18T14:30:00Z".parse::<jiff::Timestamp>().unwrap();

        assert_eq!(
            expiry.as_u64(),
            u64::try_from(expected.as_nanosecond()).unwrap()
        );
    }

    #[rstest]
    #[case::no_contract_timezone("")]
    #[case::same_contract_timezone("US/Central")]
    #[case::other_contract_timezone("Asia/Tokyo")]
    fn test_expiry_date_takes_last_trade_time_zone_over_contract_timezone(
        #[case] time_zone_id: &str,
    ) {
        let details = ContractDetails {
            time_zone_id: time_zone_id.to_string(),
            last_trade_time: String::from("08:30:00 US/Central"),
            ..Default::default()
        };

        let expiry = expiry_timestring_to_unix_nanos("20261218", Some(&details)).unwrap();
        let expected = "2026-12-18T14:30:00Z".parse::<jiff::Timestamp>().unwrap();

        assert_eq!(
            expiry.as_u64(),
            u64::try_from(expected.as_nanosecond()).unwrap()
        );
    }

    #[rstest]
    fn test_expiry_rejects_last_trade_time_with_extra_token() {
        let details = ContractDetails {
            last_trade_time: String::from("08:30:00 US/Central extra"),
            ..Default::default()
        };

        let result = expiry_timestring_to_unix_nanos("20261218", Some(&details));

        assert_eq!(
            result.unwrap_err().to_string(),
            "Invalid expiry format: 08:30:00 US/Central extra"
        );
    }

    #[rstest]
    fn test_split_last_trade_date_moves_time_and_zone_out_of_expiry() {
        let mut details = es_future_details("20261218 08:30:00 US/Central");

        split_last_trade_date(&mut details);

        assert_eq!(
            details.contract.last_trade_date_or_contract_month,
            "20261218"
        );
        assert_eq!(details.last_trade_time, "08:30:00 US/Central");
    }

    #[rstest]
    fn test_split_last_trade_date_moves_utc_time_out_of_expiry() {
        let mut details = es_future_details("20261214-15:16:00");

        split_last_trade_date(&mut details);

        assert_eq!(
            details.contract.last_trade_date_or_contract_month,
            "20261214"
        );
        assert_eq!(details.last_trade_time, "15:16:00 UTC");
    }

    #[rstest]
    #[case::date("20261218")]
    #[case::contract_month("202612")]
    #[case::empty("")]
    fn test_split_last_trade_date_keeps_expiry_without_time(#[case] expiry: &str) {
        let mut details = es_future_details(expiry);

        split_last_trade_date(&mut details);

        assert_eq!(details.contract.last_trade_date_or_contract_month, expiry);
        assert!(details.last_trade_time.is_empty());
    }

    #[rstest]
    fn test_split_last_trade_date_keeps_bond_expiry() {
        let mut details = ContractDetails {
            contract: Contract {
                security_type: SecurityType::Bond,
                last_trade_date_or_contract_month: String::from("20301115 16:00:00 US/Eastern"),
                ..Default::default()
            },
            ..Default::default()
        };

        split_last_trade_date(&mut details);

        assert_eq!(
            details.contract.last_trade_date_or_contract_month,
            "20301115 16:00:00 US/Eastern"
        );
        assert!(details.last_trade_time.is_empty());
    }

    #[rstest]
    #[case::same_contract_timezone("US/Central", "")]
    #[case::no_contract_timezone("", "")]
    #[case::other_contract_timezone("America/New_York", "")]
    #[case::other_last_trade_time("America/New_York", "10:00:00")]
    fn test_parse_future_after_split_keeps_expiry_and_stores_date(
        #[case] time_zone_id: &str,
        #[case] last_trade_time: &str,
    ) {
        let instrument_id = InstrumentId::from("ESZ6.CME");
        let mut details = es_future_details("20261218 08:30:00 US/Central");
        details.time_zone_id = time_zone_id.to_string();
        details.last_trade_time = last_trade_time.to_string();
        let unsplit = parse_ib_contract_to_instrument(&details, instrument_id).unwrap();

        split_last_trade_date(&mut details);
        let instrument = parse_ib_contract_to_instrument(&details, instrument_id).unwrap();

        let expected = "2026-12-18T14:30:00Z".parse::<jiff::Timestamp>().unwrap();
        assert_eq!(
            instrument.expiration_ns().unwrap().as_u64(),
            u64::try_from(expected.as_nanosecond()).unwrap()
        );
        assert_eq!(instrument.expiration_ns(), unsplit.expiration_ns());
        let InstrumentAny::FuturesContract(future) = instrument else {
            panic!("expected futures contract");
        };
        let info = future.info.unwrap();
        assert_eq!(
            info.get("contract")
                .and_then(|contract| contract.get("lastTradeDateOrContractMonth")),
            Some(&serde_json::Value::from("20261218"))
        );
    }

    #[rstest]
    #[case::no_contract_timezone("")]
    #[case::same_contract_timezone("UTC")]
    #[case::other_contract_timezone("US/Central")]
    fn test_parse_future_reads_utc_expiry_before_and_after_split(#[case] time_zone_id: &str) {
        let instrument_id = InstrumentId::from("ESZ6.CME");
        let mut details = es_future_details("20261214-15:16:00");
        details.time_zone_id = time_zone_id.to_string();
        let unsplit = parse_ib_contract_to_instrument(&details, instrument_id).unwrap();

        split_last_trade_date(&mut details);
        let instrument = parse_ib_contract_to_instrument(&details, instrument_id).unwrap();

        let expected = "2026-12-14T15:16:00Z".parse::<jiff::Timestamp>().unwrap();
        assert_eq!(
            instrument.expiration_ns().unwrap().as_u64(),
            u64::try_from(expected.as_nanosecond()).unwrap()
        );
        assert_eq!(instrument.expiration_ns(), unsplit.expiration_ns());
        let InstrumentAny::FuturesContract(future) = instrument else {
            panic!("expected futures contract");
        };
        let info = future.info.unwrap();
        assert_eq!(
            info.get("contract")
                .and_then(|contract| contract.get("lastTradeDateOrContractMonth")),
            Some(&serde_json::Value::from("20261214"))
        );
    }

    #[rstest]
    #[case::no_contract_timezone("")]
    #[case::other_contract_timezone("US/Central")]
    fn test_parse_future_keeps_dashed_zone_before_and_after_split(#[case] time_zone_id: &str) {
        let instrument_id = InstrumentId::from("ESZ6.CME");
        let mut details = es_future_details("20261214 15:16:00 Etc/GMT-4");
        details.time_zone_id = time_zone_id.to_string();
        let unsplit = parse_ib_contract_to_instrument(&details, instrument_id).unwrap();

        split_last_trade_date(&mut details);
        let instrument = parse_ib_contract_to_instrument(&details, instrument_id).unwrap();

        assert_eq!(details.last_trade_time, "15:16:00 Etc/GMT-4");
        // Etc/GMT-4 is UTC+4 (POSIX sign)
        let expected = "2026-12-14T11:16:00Z".parse::<jiff::Timestamp>().unwrap();
        assert_eq!(
            instrument.expiration_ns().unwrap().as_u64(),
            u64::try_from(expected.as_nanosecond()).unwrap()
        );
        assert_eq!(instrument.expiration_ns(), unsplit.expiration_ns());
        let InstrumentAny::FuturesContract(future) = instrument else {
            panic!("expected futures contract");
        };
        let info = future.info.unwrap();
        assert_eq!(
            info.get("contract")
                .and_then(|contract| contract.get("lastTradeDateOrContractMonth")),
            Some(&serde_json::Value::from("20261214"))
        );
    }

    #[rstest]
    fn test_parse_future_rejects_missing_expiry() {
        let details = ContractDetails {
            contract: Contract {
                symbol: Symbol::from("ES"),
                security_type: SecurityType::Future,
                exchange: Exchange::from("CME"),
                currency: Currency::from("USD"),
                local_symbol: String::from("ESZ6"),
                ..Default::default()
            },
            min_tick: 0.25,
            ..Default::default()
        };

        let result = parse_ib_contract_to_instrument(&details, InstrumentId::from("ESZ6.CME"));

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
                security_type: SecurityType::Option,
                exchange: Exchange::from("SMART"),
                currency: Currency::from("USD"),
                local_symbol: "SPXW  260313P06630000".to_string(),
                last_trade_date_or_contract_month: "20260313".to_string(),
                right: Some(OptionRight::Put),
                strike: 6630.0,
                multiplier: "100".to_string(),
                ..Default::default()
            },
            min_tick: 0.05,
            under_symbol: "SPX".to_string(),
            under_security_type: "IND".to_string(),
            ..Default::default()
        };

        let instrument_id = InstrumentId::new(
            NautilusSymbol::from("SPXW  260313P06630000"),
            Venue::from("SMART"),
        );

        let instrument = parse_ib_contract_to_instrument(&details, instrument_id).unwrap();

        let InstrumentAny::OptionContract(option) = instrument else {
            panic!("expected option contract");
        };

        assert_eq!(option.asset_class(), AssetClass::Index);
        assert_eq!(option.underlying(), Some(Ustr::from("^SPX")));
    }

    #[rstest]
    fn test_parse_contract_preserves_price_magnifier_in_info() {
        let details = ContractDetails {
            contract: Contract {
                symbol: Symbol::from("AAPL"),
                security_type: SecurityType::Stock,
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

        let instrument = parse_ib_contract_to_instrument(&details, instrument_id).unwrap();

        let InstrumentAny::Equity(equity) = instrument else {
            panic!("expected equity");
        };

        assert_eq!(
            equity.info.unwrap().get("priceMagnifier"),
            Some(&serde_json::Value::from(100))
        );
    }

    #[rstest]
    fn test_parse_contract_preserves_order_types_in_info() {
        let details = ContractDetails {
            contract: Contract {
                symbol: Symbol::from("AAPL"),
                security_type: SecurityType::Stock,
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

        let instrument = parse_ib_contract_to_instrument(&details, instrument_id).unwrap();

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
                security_type: SecurityType::ContinuousFuture,
                exchange: Exchange::from("CME"),
                currency: Currency::from("USD"),
                local_symbol: String::new(),
                multiplier: "50".to_string(),
                ..Default::default()
            },
            min_tick: 0.25,
            under_symbol: "ES".to_string(),
            under_security_type: "IND".to_string(),
            ..Default::default()
        };

        let instrument_id = InstrumentId::new(NautilusSymbol::from("ES"), Venue::from("CME"));

        let instrument = parse_ib_contract_to_instrument(&details, instrument_id).unwrap();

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
                security_type: SecurityType::Option,
                exchange: Exchange::from("SMART"),
                currency: Currency::from("USD"),
                local_symbol: "SPY   260120C00400000".to_string(),
                multiplier: "100".to_string(),
                ..Default::default()
            },
            min_tick: 0.05,
            under_symbol: "SPY".to_string(),
            ..Default::default()
        };

        let leg2 = ContractDetails {
            contract: Contract {
                symbol: Symbol::from("SPY"),
                security_type: SecurityType::Option,
                exchange: Exchange::from("SMART"),
                currency: Currency::from("USD"),
                local_symbol: "SPY   260120C00410000".to_string(),
                multiplier: "100".to_string(),
                ..Default::default()
            },
            min_tick: 0.01,
            under_symbol: "SPY".to_string(),
            ..Default::default()
        };

        let instrument_id =
            InstrumentId::from("(1)SPY   260120C00400000_((-1))SPY   260120C00410000.SMART");

        let spread = parse_option_spread_instrument_id(
            instrument_id,
            &[(&leg1, 1), (&leg2, -1)],
            None,
            None,
        )
        .unwrap();

        assert_eq!(spread.price_precision(), 2);
        assert_eq!(spread.price_increment(), Price::from("0.01"));
    }

    #[rstest]
    fn test_parse_futures_option_contract_divides_magnified_strike() {
        let details = ContractDetails {
            contract: Contract {
                symbol: Symbol::from("ZC"),
                security_type: SecurityType::FuturesOption,
                exchange: Exchange::from("CBOT"),
                currency: Currency::from("USD"),
                local_symbol: "OZCX6 C4630".to_string(),
                last_trade_date_or_contract_month: "20261023".to_string(),
                right: Some(OptionRight::Call),
                strike: 463.0,
                multiplier: "5000".to_string(),
                ..Default::default()
            },
            min_tick: 0.00125,
            price_magnifier: 100,
            under_symbol: "ZCZ6".to_string(),
            under_security_type: "FUT".to_string(),
            ..Default::default()
        };

        let instrument_id =
            InstrumentId::new(NautilusSymbol::from("OZCX6 C4630"), Venue::from("CBOT"));

        let instrument = parse_ib_contract_to_instrument(&details, instrument_id).unwrap();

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
                security_type: SecurityType::Future,
                exchange: Exchange::from("CBOT"),
                currency: Currency::from("USD"),
                local_symbol: "ZCZ6".to_string(),
                last_trade_date_or_contract_month: "20261214".to_string(),
                multiplier: "5000".to_string(),
                ..Default::default()
            },
            min_tick: 0.0025,
            price_magnifier: 100,
            under_symbol: "ZC".to_string(),
            ..Default::default()
        };

        let instrument_id = InstrumentId::new(NautilusSymbol::from("ZCZ6"), Venue::from("CBOT"));

        let instrument = parse_ib_contract_to_instrument(&details, instrument_id).unwrap();

        let InstrumentAny::FuturesContract(future) = instrument else {
            panic!("expected futures contract");
        };

        assert_eq!(future.price_increment, Price::from("0.0025"));
        assert_eq!(future.price_precision, 4);
        assert_eq!(future.multiplier, Quantity::from(5000));
    }

    #[rstest]
    #[case("EW1F26 P5000.XCME", "ESZ6", "20251231", "ESZ26")]
    #[case("EW1F30 P5000.XCME", "ESH0", "20291231", "ESH30")]
    #[case("EW1F6 P5000.XCME", "ESZ6", "20251231", "ESZ6")]
    fn test_futures_option_uses_actual_underlying(
        #[case] instrument_id: InstrumentId,
        #[case] underlying: &str,
        #[case] expiry: &str,
        #[case] expected: &str,
    ) {
        let details = ContractDetails {
            contract: Contract {
                symbol: Symbol::from("ES"),
                security_type: SecurityType::FuturesOption,
                currency: Currency::from("USD"),
                local_symbol: "EW1F6 P5000".to_string(),
                last_trade_date_or_contract_month: expiry.to_string(),
                right: Some(OptionRight::Put),
                strike: 5000.0,
                multiplier: "50".to_string(),
                ..Default::default()
            },
            min_tick: 0.25,
            under_symbol: underlying.to_string(),
            under_security_type: "FUT".to_string(),
            ..Default::default()
        };

        let InstrumentAny::OptionContract(option) =
            parse_ib_contract_to_instrument(&details, instrument_id).unwrap()
        else {
            panic!("expected option contract");
        };

        assert_eq!(option.underlying(), Some(Ustr::from(expected)));
        assert_eq!(option.id(), instrument_id);
        assert_eq!(option.raw_symbol(), NautilusSymbol::from("EW1F6 P5000"));
    }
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
/// This implements the same logic as Python's `parse_spread_instrument_id`.
/// Uses contract details from the first leg to determine spread properties.
///
/// # Errors
///
/// Returns an error if parsing fails.
pub fn parse_spread_instrument_id(
    instrument_id: InstrumentId,
    leg_contract_details: &[(&ibapi::contracts::ContractDetails, i32)],
    timestamp_ns: Option<UnixNanos>,
) -> anyhow::Result<OptionSpread> {
    if leg_contract_details.is_empty() {
        anyhow::bail!("leg_contract_details must be provided");
    }

    // Use contract details from first leg
    let (first_details, _) = leg_contract_details[0];
    let first_contract = &first_details.contract;

    // Extract properties from the first leg contract details
    let currency = Currency::from(first_contract.currency.to_string());
    let underlying = if first_details.under_symbol.is_empty() {
        Ustr::from(first_contract.symbol.as_str())
    } else {
        Ustr::from(first_details.under_symbol.as_str())
    };

    // Parse multiplier
    let multiplier_str = first_contract.multiplier.clone();
    let multiplier =
        Quantity::from_str(&multiplier_str).unwrap_or_else(|_| Quantity::new(100.0, 0)); // Default to 100 for options

    // Determine asset class based on security type
    let asset_class = match first_contract.security_type {
        ibapi::contracts::SecurityType::FuturesOption => AssetClass::Index, // Futures options
        _ => AssetClass::Equity,                                            // Equity options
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

    // Create the spread instrument
    let spread = OptionSpread::builder()
        .instrument_id(instrument_id)
        .raw_symbol(Symbol::from(instrument_id.symbol.as_str()))
        .asset_class(asset_class)
        .underlying(underlying)
        .strategy_type(Ustr::from("SPREAD"))
        // activation_ns (spreads don't have single activation dates)
        .activation_ns(UnixNanos::new(0))
        // expiration_ns (spreads don't have single expiration dates)
        .expiration_ns(UnixNanos::new(0))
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
    leg_contract_details: &[(&ibapi::contracts::ContractDetails, i32)],
    bag_contract: Option<&ibapi::contracts::Contract>,
    timestamp_ns: Option<UnixNanos>,
) -> anyhow::Result<OptionSpread> {
    let mut spread = parse_spread_instrument_id(instrument_id, leg_contract_details, timestamp_ns)?;
    spread.info = bag_contract
        .map(ib_contract_info_for_contract)
        .map(nautilus_core::Params::new);
    Ok(spread)
}

pub fn parse_futures_spread_instrument_id(
    instrument_id: InstrumentId,
    leg_contract_details: &[(&ibapi::contracts::ContractDetails, i32)],
    bag_contract: Option<&ibapi::contracts::Contract>,
    timestamp_ns: Option<UnixNanos>,
) -> anyhow::Result<FuturesSpread> {
    if leg_contract_details.is_empty() {
        anyhow::bail!("leg_contract_details must be provided");
    }

    let (first_details, _) = leg_contract_details[0];
    let first_contract = &first_details.contract;
    let currency = Currency::from(first_contract.currency.to_string());
    let underlying = if first_details.under_symbol.is_empty() {
        Ustr::from(first_contract.symbol.as_str())
    } else {
        Ustr::from(first_details.under_symbol.as_str())
    };

    let multiplier =
        Quantity::from_str(&first_contract.multiplier).unwrap_or_else(|_| Quantity::new(1.0, 0));
    let min_tick = leg_contract_details
        .iter()
        .map(|(details, _)| details.min_tick)
        .fold(first_details.min_tick, f64::min);
    let price_precision = tick_size_to_precision(min_tick);
    let price_increment = Price::new(min_tick, price_precision);
    let timestamp = timestamp_ns.unwrap_or_else(|| get_atomic_clock_realtime().get_time_ns());

    Ok(FuturesSpread::builder()
        .instrument_id(instrument_id)
        .raw_symbol(Symbol::from(instrument_id.symbol.as_str()))
        .asset_class(AssetClass::Index)
        .underlying(underlying)
        .strategy_type(Ustr::from("SPREAD"))
        .activation_ns(UnixNanos::new(0))
        .expiration_ns(UnixNanos::new(0))
        .currency(currency)
        .price_precision(price_precision)
        .price_increment(price_increment)
        .multiplier(multiplier)
        .lot_size(Quantity::new(1.0, 0))
        .margin_init(Decimal::ZERO)
        .margin_maint(Decimal::ZERO)
        .maybe_info(
            bag_contract
                .map(ib_contract_info_for_contract)
                .map(nautilus_core::Params::new),
        )
        .ts_event(timestamp)
        .ts_init(timestamp)
        .build()?)
}

pub fn parse_spread_instrument_any(
    instrument_id: InstrumentId,
    leg_contract_details: &[(&ibapi::contracts::ContractDetails, i32)],
    bag_contract: Option<&ibapi::contracts::Contract>,
    timestamp_ns: Option<UnixNanos>,
) -> anyhow::Result<InstrumentAny> {
    let has_future = leg_contract_details.iter().any(|(details, _)| {
        matches!(
            details.contract.security_type,
            SecurityType::Future | SecurityType::ContinuousFuture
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
            details.under_security_type.as_str(),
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
