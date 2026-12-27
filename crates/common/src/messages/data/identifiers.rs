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

use std::hash::Hash;

use ahash::AHashSet;
use anyhow::Context;
use nautilus_core::{DurationNanos, DurationNanosOutOfRangeError, Params};
use nautilus_model::{
    data::BarType,
    enums::PriceType,
    identifiers::{ClientId, InstrumentId},
    instruments::InstrumentAny,
};
use serde::{Deserialize, de::Error};

use super::PARAMS_CONTINUOUS_FUTURE_TRANSITIONS;
use crate::cache::Cache;

/// A rejected identifier count for a single-member data path.
///
/// The message contains the operation, identifier kind, and count without request parameters.
#[derive(Debug, thiserror::Error)]
#[error("{context} requires one {kind} on this adapter path, received {count}")]
pub struct IdentifierCountError {
    context: &'static str,
    kind: &'static str,
    count: usize,
}

/// Converts a single instrument ID or collection to a non-empty list.
///
/// Duplicate IDs are removed in first-occurrence order.
pub trait IntoInstrumentIds: sealed::Sealed {
    /// Returns the normalized instrument IDs.
    ///
    /// # Errors
    ///
    /// Returns an error if the collection is empty.
    fn into_instrument_ids(self) -> anyhow::Result<Vec<InstrumentId>>;
}

impl IntoInstrumentIds for InstrumentId {
    fn into_instrument_ids(self) -> anyhow::Result<Vec<InstrumentId>> {
        Ok(vec![self])
    }
}

impl IntoInstrumentIds for &InstrumentId {
    fn into_instrument_ids(self) -> anyhow::Result<Vec<InstrumentId>> {
        (*self).into_instrument_ids()
    }
}

impl IntoInstrumentIds for Vec<InstrumentId> {
    fn into_instrument_ids(mut self) -> anyhow::Result<Vec<InstrumentId>> {
        anyhow::ensure!(!self.is_empty(), "instrument IDs cannot be empty");

        deduplicate(&mut self);

        Ok(self)
    }
}

impl IntoInstrumentIds for &Vec<InstrumentId> {
    fn into_instrument_ids(self) -> anyhow::Result<Vec<InstrumentId>> {
        self.as_slice().into_instrument_ids()
    }
}

impl IntoInstrumentIds for &[InstrumentId] {
    fn into_instrument_ids(self) -> anyhow::Result<Vec<InstrumentId>> {
        self.to_vec().into_instrument_ids()
    }
}

impl<const N: usize> IntoInstrumentIds for [InstrumentId; N] {
    fn into_instrument_ids(self) -> anyhow::Result<Vec<InstrumentId>> {
        Vec::from(self).into_instrument_ids()
    }
}

impl<const N: usize> IntoInstrumentIds for &[InstrumentId; N] {
    fn into_instrument_ids(self) -> anyhow::Result<Vec<InstrumentId>> {
        self.as_slice().into_instrument_ids()
    }
}

pub(super) fn deserialize_instrument_ids<'de, D>(
    deserializer: D,
) -> Result<Vec<InstrumentId>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Vec::<InstrumentId>::deserialize(deserializer)?
        .into_instrument_ids()
        .map_err(D::Error::custom)
}

/// Checks that a list can route through one venue or an explicit client.
///
/// # Errors
///
/// Returns an error if:
/// - The list is empty.
/// - The list contains duplicate IDs.
/// - The IDs span venues without an explicit client.
pub fn ensure_routable_instrument_ids(
    instrument_ids: &[InstrumentId],
    has_client_id: bool,
) -> anyhow::Result<()> {
    let first = instrument_ids
        .first()
        .ok_or_else(|| anyhow::anyhow!("instrument IDs cannot be empty"))?;
    let mut seen = AHashSet::new();
    anyhow::ensure!(
        instrument_ids.iter().all(|id| seen.insert(*id)),
        "instrument IDs must be unique"
    );
    anyhow::ensure!(
        has_client_id || instrument_ids.iter().all(|id| id.venue == first.venue),
        "multiple instrument venues require an explicit client ID"
    );
    Ok(())
}

/// Checks identifier-list routing for instrument metadata, books, status, close, and option greeks.
///
/// External data clients handle these lists themselves.
///
/// # Errors
///
/// Returns an error if the client is not external and the list contains multiple IDs
/// with a synthetic member.
pub fn ensure_subscription_routes(
    ids: &[InstrumentId],
    client_id: Option<&ClientId>,
    cache: &Cache,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        client_id.is_some_and(|id| cache.is_external_data_client(id))
            || ids.len() <= 1
            || !ids.iter().any(InstrumentId::is_synthetic),
        "Cannot subscribe synthetic instruments for this data type"
    );
    Ok(())
}

/// The engine route shared by every member of a quote subscription.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuoteRouting {
    Client,
    Synthetic,
    Spread,
}

/// Returns the common quote route using the current instrument cache and spread parameters.
///
/// External data clients route the full list. A spread absent from the cache routes to the client.
///
/// # Errors
///
/// Returns an error if:
/// - The list is empty.
/// - The client is not external and `aggregate_spread_quotes` is neither null nor a boolean.
/// - The client is not external and the list mixes client, synthetic, and spread routes.
pub fn quote_routing(
    ids: &[InstrumentId],
    client_id: Option<&ClientId>,
    params: Option<&Params>,
    cache: &Cache,
) -> anyhow::Result<QuoteRouting> {
    let first = ids
        .first()
        .ok_or_else(|| anyhow::anyhow!("instrument IDs cannot be empty"))?;

    if client_id.is_some_and(|id| cache.is_external_data_client(id)) {
        return Ok(QuoteRouting::Client);
    }

    let aggregate_spreads = bool_from_params(params, "aggregate_spread_quotes")?;

    let classify = |id: &InstrumentId| {
        if id.is_synthetic() {
            QuoteRouting::Synthetic
        } else if aggregate_spreads && cache.instrument(id).is_some_and(InstrumentAny::is_spread) {
            QuoteRouting::Spread
        } else {
            QuoteRouting::Client
        }
    };

    let routing = classify(first);
    anyhow::ensure!(
        ids.iter().all(|id| classify(id) == routing),
        "quote identifier lists cannot mix client, synthetic, and spread routes"
    );
    Ok(routing)
}

/// Checks the spread quote settings of bars that the engine builds from quotes.
///
/// The engine builds internally aggregated bid, ask, and mid bars from quotes unless the bar type
/// is composite. Continuous future bars, marked by [`PARAMS_CONTINUOUS_FUTURE_TRANSITIONS`], also
/// come from segment quotes when their composite reference is internally aggregated. Other bar types
/// and external data clients pass without a check.
///
/// Continuous future bars take the settings check whenever `aggregate_spread_quotes` is true, as a
/// later segment can be a spread that is not cached yet.
///
/// # Errors
///
/// Returns an error if:
/// - The client is not external and `aggregate_spread_quotes` is neither null nor a boolean.
/// - The client is not external, a setting is invalid for [`SpreadQuoteParams::from_params`], and
///   either the route is spread or continuous future bars set `aggregate_spread_quotes` to true.
pub fn ensure_valid_quote_bar_params(
    bar_type: BarType,
    client_id: Option<&ClientId>,
    params: Option<&Params>,
    cache: &Cache,
) -> anyhow::Result<()> {
    let continuous =
        params.is_some_and(|params| params.contains_key(PARAMS_CONTINUOUS_FUTURE_TRANSITIONS));
    let from_ticks = if continuous {
        bar_type.composite().is_internally_aggregated()
    } else {
        !bar_type.is_composite()
    };
    let from_quotes = bar_type.is_internally_aggregated()
        && from_ticks
        && matches!(
            bar_type.spec().price_type,
            PriceType::Bid | PriceType::Ask | PriceType::Mid
        );

    if !from_quotes {
        return Ok(());
    }

    let spread_settings_apply = if continuous {
        !client_id.is_some_and(|id| cache.is_external_data_client(id))
            && bool_from_params(params, "aggregate_spread_quotes")?
    } else {
        quote_routing(&[bar_type.instrument_id()], client_id, params, cache)?
            == QuoteRouting::Spread
    };

    if spread_settings_apply {
        SpreadQuoteParams::from_params(params)?;
    }
    Ok(())
}

/// The settings of an aggregated spread quote subscription.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SpreadQuoteParams {
    /// The timer interval in seconds, or `None` to build quotes as leg quotes arrive.
    pub update_interval_seconds: Option<u64>,
    /// The delay in microseconds from each interval boundary to the quote build.
    pub quote_build_delay: u64,
    /// Whether to price option spreads without vega weighting.
    pub disable_vega_pricing: bool,
    /// The seconds vega weighting stays off after vega information is unusable.
    pub vega_pricing_timeout_seconds: u64,
    /// The maximum leg quote age in nanoseconds, or `None` for no limit.
    pub max_quote_age_ns: Option<u64>,
}

impl SpreadQuoteParams {
    /// Parses the settings from subscription parameters.
    ///
    /// An absent or null parameter takes its default, except that a null
    /// `update_interval_seconds` means `None`, as does zero.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - `disable_vega_pricing` is neither null nor a boolean.
    /// - Another setting is neither null nor an unsigned 64-bit integer.
    /// - `update_interval_seconds`, `quote_build_delay`, or `vega_pricing_timeout_seconds` exceeds
    ///   `i64::MAX` nanoseconds.
    pub fn from_params(params: Option<&Params>) -> anyhow::Result<Self> {
        let update_interval_seconds = match params
            .and_then(|params| params.get("update_interval_seconds"))
        {
            Some(value) if value.is_null() => None,
            _ => Some(u64_from_params(params, "update_interval_seconds", "seconds")?.unwrap_or(1))
                .filter(|interval| *interval > 0),
        };

        let quote_build_delay =
            u64_from_params(params, "quote_build_delay", "microseconds")?.unwrap_or(0);
        let disable_vega_pricing = bool_from_params(params, "disable_vega_pricing")?;
        let vega_pricing_timeout_seconds =
            u64_from_params(params, "vega_pricing_timeout_seconds", "seconds")?.unwrap_or(60);
        let max_quote_age_ns = u64_from_params(params, "max_quote_age_ns", "nanoseconds")?;

        if let Some(interval) = update_interval_seconds {
            ensure_timer_duration(
                "update_interval_seconds",
                DurationNanos::try_from_secs(interval),
            )?;
        }
        ensure_timer_duration(
            "quote_build_delay",
            DurationNanos::try_from_micros(quote_build_delay),
        )?;
        ensure_timer_duration(
            "vega_pricing_timeout_seconds",
            DurationNanos::try_from_secs(vega_pricing_timeout_seconds),
        )?;

        Ok(Self {
            update_interval_seconds,
            quote_build_delay,
            disable_vega_pricing,
            vega_pricing_timeout_seconds,
            max_quote_age_ns,
        })
    }
}

// A timer adds the duration to the current time, which cannot overflow within this range
fn ensure_timer_duration(
    key: &str,
    duration: Result<DurationNanos, DurationNanosOutOfRangeError>,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        duration.is_ok_and(|duration| duration.as_u64() <= i64::MAX.unsigned_abs()),
        "`{key}` parameter must not exceed i64::MAX nanoseconds"
    );
    Ok(())
}

/// Returns `None` if the parameter is absent or null.
fn u64_from_params(params: Option<&Params>, key: &str, unit: &str) -> anyhow::Result<Option<u64>> {
    params
        .and_then(|params| params.get(key))
        .filter(|value| !value.is_null())
        .map(|value| {
            value.as_u64().with_context(|| {
                format!("`{key}` parameter must be an unsigned 64-bit integer number of {unit}")
            })
        })
        .transpose()
}

/// Returns `false` if the parameter is absent or null.
fn bool_from_params(params: Option<&Params>, key: &str) -> anyhow::Result<bool> {
    params
        .and_then(|params| params.get(key))
        .filter(|value| !value.is_null())
        .map_or(Ok(false), |value| {
            value
                .as_bool()
                .with_context(|| format!("`{key}` parameter must be a boolean"))
        })
}

pub(super) fn single_instrument_id(
    instrument_ids: &[InstrumentId],
    context: &'static str,
) -> anyhow::Result<InstrumentId> {
    match instrument_ids {
        [instrument_id] => Ok(*instrument_id),
        _ => Err(IdentifierCountError {
            context,
            kind: "instrument ID",
            count: instrument_ids.len(),
        }
        .into()),
    }
}

/// Converts a single bar type or collection to a non-empty list.
///
/// Duplicate types are removed in first-occurrence order.
pub trait IntoBarTypes: sealed::Sealed {
    /// Returns the normalized bar types.
    ///
    /// # Errors
    ///
    /// Returns an error if the collection is empty.
    fn into_bar_types(self) -> anyhow::Result<Vec<BarType>>;
}

impl IntoBarTypes for BarType {
    fn into_bar_types(self) -> anyhow::Result<Vec<BarType>> {
        Ok(vec![self])
    }
}

impl IntoBarTypes for &BarType {
    fn into_bar_types(self) -> anyhow::Result<Vec<BarType>> {
        (*self).into_bar_types()
    }
}

impl IntoBarTypes for Vec<BarType> {
    fn into_bar_types(mut self) -> anyhow::Result<Vec<BarType>> {
        anyhow::ensure!(!self.is_empty(), "bar types cannot be empty");

        deduplicate(&mut self);

        Ok(self)
    }
}

impl IntoBarTypes for &Vec<BarType> {
    fn into_bar_types(self) -> anyhow::Result<Vec<BarType>> {
        self.as_slice().into_bar_types()
    }
}

impl IntoBarTypes for &[BarType] {
    fn into_bar_types(self) -> anyhow::Result<Vec<BarType>> {
        self.to_vec().into_bar_types()
    }
}

impl<const N: usize> IntoBarTypes for [BarType; N] {
    fn into_bar_types(self) -> anyhow::Result<Vec<BarType>> {
        Vec::from(self).into_bar_types()
    }
}

impl<const N: usize> IntoBarTypes for &[BarType; N] {
    fn into_bar_types(self) -> anyhow::Result<Vec<BarType>> {
        self.as_slice().into_bar_types()
    }
}

pub(super) fn deserialize_bar_types<'de, D>(deserializer: D) -> Result<Vec<BarType>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Vec::<BarType>::deserialize(deserializer)?
        .into_bar_types()
        .map_err(D::Error::custom)
}

/// Checks that a list can route through one venue or an explicit client.
///
/// # Errors
///
/// Returns an error if:
/// - The list is empty.
/// - The list contains duplicate types.
/// - The types span venues without an explicit client.
pub fn ensure_routable_bar_types(bar_types: &[BarType], has_client_id: bool) -> anyhow::Result<()> {
    let first = bar_types
        .first()
        .ok_or_else(|| anyhow::anyhow!("bar types cannot be empty"))?;
    let mut seen = AHashSet::new();
    anyhow::ensure!(
        bar_types.iter().all(|bar_type| seen.insert(*bar_type)),
        "bar types must be unique"
    );
    anyhow::ensure!(
        has_client_id
            || bar_types
                .iter()
                .all(|bar_type| bar_type.instrument_id().venue == first.instrument_id().venue),
        "multiple bar type venues require an explicit client ID"
    );
    Ok(())
}

pub(super) fn single_bar_type(
    bar_types: &[BarType],
    context: &'static str,
) -> anyhow::Result<BarType> {
    match bar_types {
        [bar_type] => Ok(*bar_type),
        _ => Err(IdentifierCountError {
            context,
            kind: "bar type",
            count: bar_types.len(),
        }
        .into()),
    }
}

fn deduplicate<T: Copy + Eq + Hash>(values: &mut Vec<T>) {
    if values.len() > 1 {
        let mut seen = AHashSet::new();
        values.retain(|value| seen.insert(*value));
    }
}

mod sealed {
    use nautilus_model::{data::BarType, identifiers::InstrumentId};

    pub trait Sealed {}

    impl Sealed for InstrumentId {}

    impl Sealed for &InstrumentId {}

    impl Sealed for Vec<InstrumentId> {}

    impl Sealed for &Vec<InstrumentId> {}

    impl Sealed for &[InstrumentId] {}

    impl<const N: usize> Sealed for [InstrumentId; N] {}

    impl<const N: usize> Sealed for &[InstrumentId; N] {}

    impl Sealed for BarType {}

    impl Sealed for &BarType {}

    impl Sealed for Vec<BarType> {}

    impl Sealed for &Vec<BarType> {}

    impl Sealed for &[BarType] {}

    impl<const N: usize> Sealed for [BarType; N] {}

    impl<const N: usize> Sealed for &[BarType; N] {}
}

#[cfg(test)]
mod tests {
    use nautilus_model::instruments::stubs::futures_spread_es;
    use serde_json::json;

    use super::*;

    #[rstest::rstest]
    fn converts_single_inputs() {
        let instrument_id = InstrumentId::from("BTC/USD.SIM");

        assert_eq!(
            instrument_id.into_instrument_ids().unwrap(),
            vec![instrument_id]
        );
        assert_eq!(
            (&instrument_id).into_instrument_ids().unwrap(),
            vec![instrument_id]
        );
    }

    #[rstest::rstest]
    #[case::singleton(["BTC/USD.SIM"], &["BTC/USD.SIM"])]
    #[case::repeated_single_id(
        ["ETH/USD.SIM", "ETH/USD.SIM", "ETH/USD.SIM"],
        &["ETH/USD.SIM"]
    )]
    #[case::distinct_ids(
        ["SOL/USD.SIM", "BTC/USD.SIM", "ETH/USD.SIM"],
        &["SOL/USD.SIM", "BTC/USD.SIM", "ETH/USD.SIM"]
    )]
    #[case::interleaved_duplicates_two_ids(
        ["ETH/USD.SIM", "BTC/USD.SIM", "ETH/USD.SIM"],
        &["ETH/USD.SIM", "BTC/USD.SIM"]
    )]
    #[case::interleaved_duplicates_three_ids(
        [
            "SOL/USD.SIM", "ETH/USD.SIM", "SOL/USD.SIM", "BTC/USD.SIM",
            "ETH/USD.SIM", "BTC/USD.SIM", "SOL/USD.SIM"
        ],
        &["SOL/USD.SIM", "ETH/USD.SIM", "BTC/USD.SIM"]
    )]
    #[case::same_symbol_different_venues(
        ["BTC/USD.OTHER", "BTC/USD.SIM", "BTC/USD.OTHER"],
        &["BTC/USD.OTHER", "BTC/USD.SIM"]
    )]
    fn converts_collection_inputs_in_first_occurrence_order<const N: usize>(
        #[case] input: [&str; N],
        #[case] expected: &[&str],
    ) {
        let input = input.map(InstrumentId::from);
        let expected: Vec<_> = expected.iter().copied().map(InstrumentId::from).collect();
        let vector = input.to_vec();

        assert_eq!(input.into_instrument_ids().unwrap(), expected);
        assert_eq!((&input).into_instrument_ids().unwrap(), expected);
        assert_eq!(input.as_slice().into_instrument_ids().unwrap(), expected);
        assert_eq!((&vector).into_instrument_ids().unwrap(), expected);
        assert_eq!(vector.into_instrument_ids().unwrap(), expected);
    }

    #[rstest::rstest]
    fn rejects_empty_collection_inputs() {
        let input: [InstrumentId; 0] = [];
        let vector = Vec::<InstrumentId>::new();

        assert_eq!(
            input.into_instrument_ids().unwrap_err().to_string(),
            "instrument IDs cannot be empty"
        );
        assert_eq!(
            (&input).into_instrument_ids().unwrap_err().to_string(),
            "instrument IDs cannot be empty"
        );
        assert_eq!(
            input
                .as_slice()
                .into_instrument_ids()
                .unwrap_err()
                .to_string(),
            "instrument IDs cannot be empty"
        );
        assert_eq!(
            (&vector).into_instrument_ids().unwrap_err().to_string(),
            "instrument IDs cannot be empty"
        );
        assert_eq!(
            vector.into_instrument_ids().unwrap_err().to_string(),
            "instrument IDs cannot be empty"
        );
    }

    #[rstest::rstest]
    fn normalizes_full_bar_types_in_first_occurrence_order() {
        let first = BarType::from("BTC/USD.SIM-1-MINUTE-LAST-EXTERNAL");
        let second = BarType::from("BTC/USD.SIM-5-MINUTE-LAST-EXTERNAL");
        let composite = BarType::from("BTC/USD.SIM-5-MINUTE-LAST-INTERNAL@1-MINUTE-EXTERNAL");
        let input = [second, first, composite, first, second];
        let expected = vec![second, first, composite];

        assert_eq!(first.into_bar_types().unwrap(), vec![first]);
        assert_eq!((&first).into_bar_types().unwrap(), vec![first]);
        assert_eq!(input.into_bar_types().unwrap(), expected);
        assert_eq!((&input).into_bar_types().unwrap(), expected);
        assert_eq!(input.as_slice().into_bar_types().unwrap(), expected);
        assert_eq!(input.to_vec().into_bar_types().unwrap(), expected);
        assert_eq!((&input.to_vec()).into_bar_types().unwrap(), expected);
    }

    #[rstest::rstest]
    #[case::absent(
        json!({}),
        SpreadQuoteParams {
            update_interval_seconds: Some(1),
            quote_build_delay: 0,
            disable_vega_pricing: false,
            vega_pricing_timeout_seconds: 60,
            max_quote_age_ns: None,
        }
    )]
    #[case::null(
        json!({
            "update_interval_seconds": null,
            "quote_build_delay": null,
            "disable_vega_pricing": null,
            "vega_pricing_timeout_seconds": null,
            "max_quote_age_ns": null,
        }),
        SpreadQuoteParams {
            update_interval_seconds: None,
            quote_build_delay: 0,
            disable_vega_pricing: false,
            vega_pricing_timeout_seconds: 60,
            max_quote_age_ns: None,
        }
    )]
    #[case::zero(
        json!({
            "update_interval_seconds": 0,
            "quote_build_delay": 0,
            "disable_vega_pricing": false,
            "vega_pricing_timeout_seconds": 0,
            "max_quote_age_ns": 0,
        }),
        SpreadQuoteParams {
            update_interval_seconds: None,
            quote_build_delay: 0,
            disable_vega_pricing: false,
            vega_pricing_timeout_seconds: 0,
            max_quote_age_ns: Some(0),
        }
    )]
    #[case::valid(
        json!({
            "update_interval_seconds": 5,
            "quote_build_delay": 100,
            "disable_vega_pricing": true,
            "vega_pricing_timeout_seconds": 30,
            "max_quote_age_ns": 500,
        }),
        SpreadQuoteParams {
            update_interval_seconds: Some(5),
            quote_build_delay: 100,
            disable_vega_pricing: true,
            vega_pricing_timeout_seconds: 30,
            max_quote_age_ns: Some(500),
        }
    )]
    #[case::largest(
        json!({
            "update_interval_seconds": 9_223_372_036_u64,
            "quote_build_delay": 9_223_372_036_854_775_u64,
            "vega_pricing_timeout_seconds": 9_223_372_036_u64,
            "max_quote_age_ns": u64::MAX,
        }),
        SpreadQuoteParams {
            update_interval_seconds: Some(9_223_372_036),
            quote_build_delay: 9_223_372_036_854_775,
            disable_vega_pricing: false,
            vega_pricing_timeout_seconds: 9_223_372_036,
            max_quote_age_ns: Some(u64::MAX),
        }
    )]
    fn parses_spread_quote_params(
        #[case] params: serde_json::Value,
        #[case] expected: SpreadQuoteParams,
    ) {
        let params: Params = serde_json::from_value(params).unwrap();

        assert_eq!(
            SpreadQuoteParams::from_params(Some(&params)).unwrap(),
            expected
        );
    }

    #[rstest::rstest]
    fn parses_missing_spread_quote_params() {
        assert_eq!(
            SpreadQuoteParams::from_params(None).unwrap(),
            SpreadQuoteParams {
                update_interval_seconds: Some(1),
                quote_build_delay: 0,
                disable_vega_pricing: false,
                vega_pricing_timeout_seconds: 60,
                max_quote_age_ns: None,
            }
        );
    }

    #[rstest::rstest]
    #[case::update_interval("update_interval_seconds", 9_223_372_037)]
    #[case::update_interval_max("update_interval_seconds", u64::MAX)]
    #[case::quote_build_delay("quote_build_delay", 9_223_372_036_854_776)]
    #[case::quote_build_delay_max("quote_build_delay", u64::MAX)]
    #[case::vega_pricing_timeout("vega_pricing_timeout_seconds", 9_223_372_037)]
    #[case::vega_pricing_timeout_max("vega_pricing_timeout_seconds", u64::MAX)]
    fn rejects_spread_quote_durations_beyond_the_timer_range(
        #[case] key: &str,
        #[case] value: u64,
    ) {
        let params: Params = serde_json::from_value(json!({key: value})).unwrap();

        assert_eq!(
            SpreadQuoteParams::from_params(Some(&params))
                .unwrap_err()
                .to_string(),
            format!("`{key}` parameter must not exceed i64::MAX nanoseconds")
        );
    }

    #[rstest::rstest]
    #[case::bid("1-MINUTE-BID-INTERNAL", false, true)]
    #[case::ask("1-MINUTE-ASK-INTERNAL", false, true)]
    #[case::mid("1-MINUTE-MID-INTERNAL", false, true)]
    #[case::trades("1-MINUTE-LAST-INTERNAL", false, false)]
    #[case::external("1-MINUTE-BID-EXTERNAL", false, false)]
    #[case::composite("5-MINUTE-BID-INTERNAL@1-MINUTE-EXTERNAL", false, false)]
    #[case::external_client("1-MINUTE-BID-INTERNAL", true, false)]
    fn checks_spread_settings_of_bars_built_from_quotes(
        #[case] bar_spec: &str,
        #[case] external: bool,
        #[case] rejected: bool,
    ) {
        let spread = futures_spread_es();
        let bar_type = BarType::from(format!("{}-{bar_spec}", spread.id).as_str());
        let client_id = ClientId::from("ROUTED");
        let mut cache = Cache::default();
        cache
            .add_instrument(InstrumentAny::FuturesSpread(spread))
            .unwrap();

        if external {
            cache.add_external_data_client(client_id);
        }
        let params: Params = serde_json::from_value(json!({
            "aggregate_spread_quotes": true,
            "update_interval_seconds": 1.0,
        }))
        .unwrap();

        let result =
            ensure_valid_quote_bar_params(bar_type, Some(&client_id), Some(&params), &cache);

        assert_eq!(
            result.err().map(|e| e.to_string()),
            rejected.then(|| {
                "`update_interval_seconds` parameter must be an unsigned 64-bit integer number \
                 of seconds"
                    .to_string()
            })
        );
    }

    const INTERVAL_ERROR: &str =
        "`update_interval_seconds` parameter must be an unsigned 64-bit integer number of seconds";

    #[rstest::rstest]
    #[case::bid("1-MINUTE-BID-INTERNAL", false, json!(true), Some(INTERVAL_ERROR))]
    #[case::composite_internal(
        "5-MINUTE-MID-INTERNAL@1-MINUTE-INTERNAL",
        false,
        json!(true),
        Some(INTERVAL_ERROR)
    )]
    #[case::flag_not_boolean(
        "1-MINUTE-ASK-INTERNAL",
        false,
        json!("true"),
        Some("`aggregate_spread_quotes` parameter must be a boolean")
    )]
    #[case::flag_null("1-MINUTE-BID-INTERNAL", false, json!(null), None)]
    #[case::flag_false("1-MINUTE-BID-INTERNAL", false, json!(false), None)]
    #[case::trades("1-MINUTE-LAST-INTERNAL", false, json!(true), None)]
    #[case::external("1-MINUTE-BID-EXTERNAL", false, json!(true), None)]
    #[case::composite_external("5-MINUTE-BID-INTERNAL@1-MINUTE-EXTERNAL", false, json!(true), None)]
    #[case::external_client("1-MINUTE-BID-INTERNAL", true, json!(true), None)]
    fn checks_spread_settings_of_continuous_future_bars(
        #[case] bar_spec: &str,
        #[case] external: bool,
        #[case] aggregate: serde_json::Value,
        #[case] expected_error: Option<&str>,
    ) {
        let bar_type = BarType::from(format!("ES.GLBX-{bar_spec}").as_str());
        let client_id = ClientId::from("ROUTED");
        let mut cache = Cache::default();

        if external {
            cache.add_external_data_client(client_id);
        }
        let params: Params = serde_json::from_value(json!({
            "continuous_future_transitions": [],
            "aggregate_spread_quotes": aggregate,
            "update_interval_seconds": 1.0,
        }))
        .unwrap();

        let result =
            ensure_valid_quote_bar_params(bar_type, Some(&client_id), Some(&params), &cache);

        assert_eq!(
            result.err().map(|e| e.to_string()).as_deref(),
            expected_error
        );
    }

    #[rstest::rstest]
    #[case::absent(json!({}), QuoteRouting::Client)]
    #[case::null(json!({"aggregate_spread_quotes": null}), QuoteRouting::Client)]
    #[case::disabled(json!({"aggregate_spread_quotes": false}), QuoteRouting::Client)]
    #[case::enabled(json!({"aggregate_spread_quotes": true}), QuoteRouting::Spread)]
    fn routes_spread_quotes_by_aggregate_flag(
        #[case] params: serde_json::Value,
        #[case] expected: QuoteRouting,
    ) {
        let spread = futures_spread_es();
        let spread_id = spread.id;
        let mut cache = Cache::default();
        cache
            .add_instrument(InstrumentAny::FuturesSpread(spread))
            .unwrap();
        let params: Params = serde_json::from_value(params).unwrap();

        assert_eq!(
            quote_routing(&[spread_id], None, Some(&params), &cache).unwrap(),
            expected
        );
    }

    #[rstest::rstest]
    fn rejects_empty_bar_type_inputs() {
        let empty: [BarType; 0] = [];
        let vector = Vec::<BarType>::new();
        assert_eq!(
            empty.into_bar_types().unwrap_err().to_string(),
            "bar types cannot be empty"
        );
        assert!((&empty).into_bar_types().is_err());
        assert!(empty.as_slice().into_bar_types().is_err());
        assert!((&vector).into_bar_types().is_err());
        assert!(vector.into_bar_types().is_err());
    }
}
