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

//! Identifiers for the trading domain model.
//!
//! # Design notes
//!
//! - `TradeId` remains a fixed-size `StackStr` with a 36-character limit.
//! - High-cardinality external IDs must not use `Ustr`, because interning
//!   unique values grows process memory without bound.
//! - Some identifiers still use fixed-size `repr(C)` storage because the
//!   supported C ABI shares raw layout by value.
//! - A deeper storage redesign is deferred until the C ABI can move to
//!   conversion-based bindings instead of layout sharing.

use std::str::FromStr;

use nautilus_core::correctness::CorrectnessError;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

#[macro_use]
mod macros;

pub mod account_id;
pub mod actor_id;
pub mod client_id;
pub mod client_order_id;
pub mod component_id;
pub mod exec_algorithm_id;
pub mod futures;
pub mod instrument_id;
pub mod option_instrument_id;
pub mod option_series_id;
pub mod order_list_id;
pub mod position_id;
pub mod strategy_id;
pub mod symbol;
pub mod trade_id;
pub mod trader_id;
pub mod venue;
pub mod venue_order_id;

#[cfg(any(test, feature = "test-support"))]
pub mod stubs;

// Re-exports
pub use crate::identifiers::{
    account_id::AccountId,
    actor_id::ActorId,
    client_id::ClientId,
    client_order_id::ClientOrderId,
    component_id::ComponentId,
    exec_algorithm_id::ExecAlgorithmId,
    instrument_id::{GENERIC_SPREAD_ID_SEPARATOR, InstrumentId, InstrumentIdError},
    option_instrument_id::{
        OptionContractSpec, OptionInstrumentIdError, OptionSymbologyScheme,
        cme_globex_option_symbol, compute_option_instrument_id, osi_option_symbol,
    },
    option_series_id::{OptionSeriesId, OptionSeriesIdError},
    order_list_id::OrderListId,
    position_id::PositionId,
    strategy_id::{
        StrategyId, UNASSIGNED_ORDER_ID_TAG, check_order_id_tag, normalize_order_id_tag,
    },
    symbol::Symbol,
    trade_id::TradeId,
    trader_id::TraderId,
    venue::Venue,
    venue_order_id::VenueOrderId,
};

/// Creates a generic spread instrument ID from `(instrument_id, ratio)` legs.
///
/// Sorts the legs by symbol and joins them with [`GENERIC_SPREAD_ID_SEPARATOR`], formatting a
/// positive ratio as `(ratio)symbol` and a negative ratio as `((ratio))symbol`. For example,
/// `MSFT.NASDAQ` with ratio 1 and `AAPL.NASDAQ` with ratio -2 produce
/// `((2))AAPL___(1)MSFT.NASDAQ`.
///
/// A leg symbol that contains the separator or ends with `_` produces an ID that does not parse
/// back into the same legs.
///
/// # Errors
///
/// Returns an error if:
/// - Fewer than two legs are given.
/// - A ratio is zero or `i64::MIN`.
/// - The legs have different venues.
pub fn new_generic_spread_id(
    instrument_ratios: &[(InstrumentId, i64)],
) -> anyhow::Result<InstrumentId> {
    anyhow::ensure!(
        instrument_ratios.len() > 1,
        "instrument_ratios list needs to have at least 2 legs"
    );

    let first_venue = instrument_ratios[0].0.venue;

    for (instrument_id, ratio) in instrument_ratios {
        anyhow::ensure!(*ratio != 0, "ratio cannot be zero");
        anyhow::ensure!(*ratio != i64::MIN, "ratio cannot be i64::MIN");
        anyhow::ensure!(
            instrument_id.venue == first_venue,
            "All venues must match. Expected {first_venue}, was {}",
            instrument_id.venue
        );
    }

    let mut sorted_ratios = instrument_ratios.to_vec();
    sorted_ratios.sort_by_key(|(instrument_id, _)| instrument_id.symbol);

    let symbol_parts: Vec<String> = sorted_ratios
        .into_iter()
        .map(|(instrument_id, ratio)| {
            if ratio > 0 {
                format!("({ratio}){}", instrument_id.symbol)
            } else {
                format!("(({})){}", ratio.abs(), instrument_id.symbol)
            }
        })
        .collect();

    Ok(InstrumentId::new(
        Symbol::new(symbol_parts.join(GENERIC_SPREAD_ID_SEPARATOR)),
        first_venue,
    ))
}

/// Parses a generic spread instrument ID into `(instrument_id, ratio)` legs.
///
/// Accepts the format [`new_generic_spread_id`] produces and returns the legs in the order they
/// appear in the symbol, with a negative ratio for each `((ratio))symbol` leg. Each ratio must be
/// non-zero and contain only ASCII digits, so a sign inside the parentheses is rejected.
///
/// # Errors
///
/// Returns an error if:
/// - The symbol does not contain [`GENERIC_SPREAD_ID_SEPARATOR`].
/// - A leg is not in the `(ratio)symbol` or `((ratio))symbol` format.
pub fn parse_generic_spread_id_legs(
    instrument_id: &InstrumentId,
) -> anyhow::Result<Vec<(InstrumentId, i64)>> {
    let symbol = instrument_id.symbol.as_str();
    anyhow::ensure!(
        symbol.contains(GENERIC_SPREAD_ID_SEPARATOR),
        "Invalid generic spread instrument ID: {instrument_id}"
    );

    symbol
        .split(GENERIC_SPREAD_ID_SEPARATOR)
        .map(|component| {
            parse_generic_spread_leg(component, instrument_id.venue)
                .ok_or_else(|| anyhow::anyhow!("Invalid generic spread leg component: {component}"))
        })
        .collect()
}

fn parse_generic_spread_leg(component: &str, venue: Venue) -> Option<(InstrumentId, i64)> {
    if let Some(rest) = component.strip_prefix("((") {
        let (ratio, symbol) = rest.split_once("))")?;
        return parse_generic_spread_leg_parts(ratio, symbol, venue, -1);
    }

    let rest = component.strip_prefix('(')?;
    let (ratio, symbol) = rest.split_once(')')?;
    parse_generic_spread_leg_parts(ratio, symbol, venue, 1)
}

fn parse_generic_spread_leg_parts(
    ratio: &str,
    symbol: &str,
    venue: Venue,
    sign: i64,
) -> Option<(InstrumentId, i64)> {
    // Only digit ratios are valid: `parse::<i64>` would accept a leading sign,
    // silently flipping the sign encoded by the surrounding parentheses.
    if !ratio.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }

    let ratio = ratio.parse::<i64>().ok()?.checked_mul(sign)?;
    if ratio == 0 {
        return None;
    }

    let symbol = Symbol::new_checked(symbol).ok()?;
    Some((InstrumentId::new(symbol, venue), ratio))
}

impl_from_str_for_identifier!(account_id::AccountId);
impl_from_str_for_identifier!(actor_id::ActorId);
impl_from_str_for_identifier!(client_id::ClientId);
impl_from_str_for_identifier!(client_order_id::ClientOrderId);
impl_from_str_for_identifier!(component_id::ComponentId);
impl_from_str_for_identifier!(exec_algorithm_id::ExecAlgorithmId);
impl_from_str_for_identifier!(order_list_id::OrderListId);
impl_from_str_for_identifier!(position_id::PositionId);
impl_from_str_for_identifier!(strategy_id::StrategyId);
impl_from_str_for_identifier!(symbol::Symbol);
impl_from_str_for_identifier!(trade_id::TradeId);
impl_from_str_for_identifier!(trader_id::TraderId);
impl_from_str_for_identifier!(venue::Venue);
impl_from_str_for_identifier!(venue_order_id::VenueOrderId);

impl_serialization_for_identifier!(account_id::AccountId);
impl_serialization_for_identifier!(actor_id::ActorId);
impl_serialization_for_identifier!(client_id::ClientId);
impl_serialization_for_identifier!(client_order_id::ClientOrderId);
impl_serialization_for_identifier!(component_id::ComponentId);
impl_serialization_for_identifier!(exec_algorithm_id::ExecAlgorithmId);
impl_serialization_for_identifier!(order_list_id::OrderListId);
impl_serialization_for_identifier!(position_id::PositionId);
impl_serialization_for_identifier!(strategy_id::StrategyId);
impl_serialization_for_identifier!(symbol::Symbol);
impl_serialization_for_identifier!(trader_id::TraderId);
impl_serialization_for_identifier!(venue::Venue);
impl_serialization_for_identifier!(venue_order_id::VenueOrderId);

impl_as_ref_for_identifier!(account_id::AccountId);
impl_as_ref_for_identifier!(actor_id::ActorId);
impl_as_ref_for_identifier!(client_id::ClientId);
impl_as_ref_for_identifier!(client_order_id::ClientOrderId);
impl_as_ref_for_identifier!(component_id::ComponentId);
impl_as_ref_for_identifier!(exec_algorithm_id::ExecAlgorithmId);
impl_as_ref_for_identifier!(order_list_id::OrderListId);
impl_as_ref_for_identifier!(position_id::PositionId);
impl_as_ref_for_identifier!(strategy_id::StrategyId);
impl_as_ref_for_identifier!(symbol::Symbol);
impl_as_ref_for_identifier!(trader_id::TraderId);
impl_as_ref_for_identifier!(venue::Venue);
impl_as_ref_for_identifier!(venue_order_id::VenueOrderId);

/// Print interned string cache statistics for debugging purposes.
pub fn interned_string_stats() {
    ustr::string_cache_iter().for_each(|s| println!("{s}"));
}

#[cfg(test)]
mod tests {
    use std::{fmt::Display, str::FromStr};

    use nautilus_core::correctness::CorrectnessError;
    use rstest::rstest;

    use super::*;

    const NON_ASCII: &str = "é";

    #[rstest]
    fn test_new_generic_spread_id_sorts_and_formats_legs() {
        let msft = InstrumentId::from("MSFT.NASDAQ");
        let aapl = InstrumentId::from("AAPL.NASDAQ");

        let spread = new_generic_spread_id(&[(msft, 1), (aapl, -2)]).unwrap();

        assert_eq!(spread, InstrumentId::from("((2))AAPL___(1)MSFT.NASDAQ"));
    }

    #[rstest]
    #[case(
        vec![("MSFT.NASDAQ", 1)],
        "instrument_ratios list needs to have at least 2 legs"
    )]
    #[case(vec![("MSFT.NASDAQ", 0), ("AAPL.NASDAQ", 1)], "ratio cannot be zero")]
    #[case(
        vec![("MSFT.NASDAQ", 1), ("AAPL.XNAS", 1)],
        "All venues must match. Expected NASDAQ, was XNAS"
    )]
    #[case(vec![("MSFT.NASDAQ", i64::MIN), ("AAPL.NASDAQ", 1)], "ratio cannot be i64::MIN")]
    fn test_new_generic_spread_id_rejects_invalid_legs(
        #[case] legs: Vec<(&str, i64)>,
        #[case] expected: &str,
    ) {
        let legs: Vec<(InstrumentId, i64)> = legs
            .into_iter()
            .map(|(instrument_id, ratio)| (InstrumentId::from(instrument_id), ratio))
            .collect();

        let result = new_generic_spread_id(&legs);

        assert_eq!(result.unwrap_err().to_string(), expected);
    }

    #[rstest]
    #[case("((-2))AAPL___(1)MSFT.NASDAQ", "((-2))AAPL")] // Signed ratio in negative leg
    #[case("(+1)MSFT___(2)AAPL.NASDAQ", "(+1)MSFT")] // Signed ratio in positive leg
    #[case("(-1)MSFT___(2)AAPL.NASDAQ", "(-1)MSFT")] // Signed ratio in positive leg
    #[case("()MSFT___(2)AAPL.NASDAQ", "()MSFT")] // Empty ratio
    #[case("(1a)MSFT___(2)AAPL.NASDAQ", "(1a)MSFT")] // Non-digit ratio
    fn test_parse_generic_spread_id_legs_rejects_non_digit_ratios(
        #[case] value: &str,
        #[case] component: &str,
    ) {
        let result = parse_generic_spread_id_legs(&InstrumentId::from(value));

        assert_eq!(
            result.unwrap_err().to_string(),
            format!("Invalid generic spread leg component: {component}")
        );
    }

    #[rstest]
    #[case("(0)MSFT___(2)AAPL.NASDAQ", "(0)MSFT")] // Zero ratio
    #[case("(1)___(2)AAPL.NASDAQ", "(1)")] // Empty symbol
    #[case("(1) ___(2)AAPL.NASDAQ", "(1) ")] // Whitespace symbol
    #[case("MSFT___(2)AAPL.NASDAQ", "MSFT")] // Missing ratio
    #[case(
        "(9223372036854775808)MSFT___(2)AAPL.NASDAQ",
        "(9223372036854775808)MSFT"
    )] // Ratio overflows i64
    fn test_parse_generic_spread_id_legs_rejects_malformed_legs(
        #[case] value: &str,
        #[case] component: &str,
    ) {
        let result = parse_generic_spread_id_legs(&InstrumentId::from(value));

        assert_eq!(
            result.unwrap_err().to_string(),
            format!("Invalid generic spread leg component: {component}")
        );
    }

    #[rstest]
    fn test_parse_generic_spread_id_legs_rejects_id_without_separator() {
        let result = parse_generic_spread_id_legs(&InstrumentId::from("(1)MSFT.NASDAQ"));

        assert_eq!(
            result.unwrap_err().to_string(),
            "Invalid generic spread instrument ID: (1)MSFT.NASDAQ"
        );
    }

    #[rstest]
    fn test_generic_spread_id_round_trip() {
        let spread = new_generic_spread_id(&[
            (InstrumentId::from("ESM4 P5230.XCME"), -1),
            (InstrumentId::from("ESM4 P5250.XCME"), 1),
        ])
        .unwrap();

        assert_eq!(
            parse_generic_spread_id_legs(&spread).unwrap(),
            vec![
                (InstrumentId::from("ESM4 P5230.XCME"), -1),
                (InstrumentId::from("ESM4 P5250.XCME"), 1),
            ]
        );
    }

    #[rstest]
    #[case::account(parse::<AccountId>, "BROKER-123456", Err(non_ascii_error()))]
    #[case::actor(parse::<ActorId>, "ACTOR-ALPHA", Err(non_ascii_error()))]
    #[case::client(parse::<ClientId>, "CLIENT-7", Err(non_ascii_error()))]
    #[case::client_order(parse::<ClientOrderId>, "ORDER-123", Err(non_ascii_error()))]
    #[case::component(parse::<ComponentId>, "COMPONENT-8", Err(non_ascii_error()))]
    #[case::exec_algorithm(parse::<ExecAlgorithmId>, "TWAP-9", Err(non_ascii_error()))]
    #[case::order_list(parse::<OrderListId>, "LIST-10", Err(non_ascii_error()))]
    #[case::position(parse::<PositionId>, "POSITION-11", Ok(NON_ASCII.to_owned()))]
    #[case::strategy(parse::<StrategyId>, "STRATEGY-012", Err(non_ascii_error()))]
    #[case::symbol(parse::<Symbol>, "BTC-USDT", Ok(NON_ASCII.to_owned()))]
    #[case::trader(parse::<TraderId>, "TRADER-014", Err(non_ascii_error()))]
    #[case::venue(parse::<Venue>, "XNAS", Err(non_ascii_error()))]
    #[case::venue_order(parse::<VenueOrderId>, "VENUE-ORDER-15", Err(non_ascii_error()))]
    fn test_from_str_preserves_values_and_validation(
        #[case] parse: Parser,
        #[case] value: &str,
        #[case] expected_non_ascii: Result<String, CorrectnessError>,
    ) {
        let valid = parse(value);
        let empty = parse("");
        let whitespace = parse(" ");
        let non_ascii = parse(NON_ASCII);

        assert_eq!(valid, Ok(value.to_owned()));
        assert_eq!(
            empty,
            Err(CorrectnessError::EmptyString {
                param: "value".to_owned(),
            })
        );
        assert_eq!(
            whitespace,
            Err(CorrectnessError::WhitespaceString {
                param: "value".to_owned(),
            })
        );
        assert_eq!(non_ascii, expected_non_ascii);
    }

    fn non_ascii_error() -> CorrectnessError {
        CorrectnessError::NonAsciiString {
            param: "value".to_owned(),
            value: NON_ASCII.to_owned(),
        }
    }

    type Parser = fn(&str) -> Result<String, CorrectnessError>;

    fn parse<T: FromStr<Err = CorrectnessError> + Display>(
        value: &str,
    ) -> Result<String, CorrectnessError> {
        value.parse::<T>().map(|value| value.to_string())
    }
}
