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

//! Parsing utilities for the Polymarket adapter.

use ahash::AHashMap;
use alloy_primitives::U256;
pub(crate) use nautilus_core::serialization::decimal::parse as parse_decimal_exact;
pub use nautilus_core::serialization::{
    decimal::{
        deserialize_json as deserialize_decimal_from_json,
        deserialize_optional_json as deserialize_optional_decimal_from_json,
    },
    serialize_decimal_as_str, serialize_optional_decimal_as_str,
};
use nautilus_model::identifiers::TradeId;
use rust_decimal::Decimal;
use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error};
use serde_json::{Number, value::RawValue};

use crate::common::{
    consts::{MARKET_VERSION_V2, SUPPORTED_MARKET_VERSION},
    enums::PolymarketOrderSide,
};

pub(crate) fn validate_market_version(version: Option<&str>) -> anyhow::Result<()> {
    anyhow::ensure!(
        version == Some(SUPPORTED_MARKET_VERSION),
        "Unsupported Polymarket market protocol {}; only {SUPPORTED_MARKET_VERSION} CTF markets are supported",
        version.unwrap_or("missing"),
    );
    Ok(())
}

pub(crate) fn validate_data_market_version(version: Option<&str>) -> anyhow::Result<&str> {
    match version {
        Some(version @ (SUPPORTED_MARKET_VERSION | MARKET_VERSION_V2)) => Ok(version),
        _ => anyhow::bail!(
            "Unsupported Polymarket data protocol {}; expected v1 or v2",
            version.unwrap_or("missing"),
        ),
    }
}

pub(crate) fn validate_execution_market(
    version: Option<&str>,
    asset_id: &str,
) -> anyhow::Result<()> {
    if validate_data_market_version(version)? == MARKET_VERSION_V2 {
        let position_id = U256::from_str_radix(asset_id, 10)?;
        anyhow::ensure!(
            position_id.to_be_bytes::<32>()[0] != 3,
            "Unsupported Polymarket Combo execution",
        );
    }

    Ok(())
}

pub(crate) fn validate_outcome_ids(ids: &[String]) -> anyhow::Result<()> {
    anyhow::ensure!(
        ids.len() == 2,
        "Expected 2 asset IDs, received {}",
        ids.len()
    );
    let mut parsed = Vec::with_capacity(2);

    for id in ids {
        anyhow::ensure!(
            !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit()),
            "Invalid Polymarket asset ID '{id}': expected decimal uint256",
        );
        parsed.push(U256::from_str_radix(id, 10)?);
    }

    anyhow::ensure!(parsed[0] != parsed[1], "Duplicate Polymarket asset IDs");
    Ok(())
}

pub(crate) fn validate_outcomes(outcomes: &[String]) -> anyhow::Result<()> {
    anyhow::ensure!(
        outcomes.len() == 2
            && outcomes.iter().all(|outcome| !outcome.trim().is_empty())
            && outcomes[0] != outcomes[1],
        "Expected 2 distinct nonempty Polymarket outcomes",
    );
    Ok(())
}

/// Deserializes a decimal directly from its JSON number token without an `f64` conversion.
pub fn deserialize_decimal_from_json_number<'de, D>(deserializer: D) -> Result<Decimal, D::Error>
where
    D: Deserializer<'de>,
{
    let raw = Box::<RawValue>::deserialize(deserializer)?;
    parse_decimal_exact(raw.get()).map_err(D::Error::custom)
}

/// Deserializes an optional decimal directly from its JSON number token.
pub fn deserialize_optional_decimal_from_json_number<'de, D>(
    deserializer: D,
) -> Result<Option<Decimal>, D::Error>
where
    D: Deserializer<'de>,
{
    Option::<Box<RawValue>>::deserialize(deserializer)?
        .map(|raw| parse_decimal_exact(raw.get()).map_err(D::Error::custom))
        .transpose()
}

pub(crate) fn decimal_from_json(raw: &RawValue) -> anyhow::Result<Decimal> {
    Ok(deserialize_decimal_from_json(raw)?)
}

/// Deserializes an exact decimal from a numeric string.
///
/// # Errors
///
/// Returns an error if the JSON shape is unsupported or a value cannot be represented exactly.
pub fn deserialize_decimal_from_str<'de, D>(deserializer: D) -> Result<Decimal, D::Error>
where
    D: Deserializer<'de>,
{
    let value = std::borrow::Cow::<'de, str>::deserialize(deserializer)?;
    parse_decimal_exact(&value).map_err(D::Error::custom)
}

/// Deserializes an optional exact decimal, treating empty strings as absent.
///
/// # Errors
///
/// Returns an error if the JSON shape is unsupported or a value cannot be represented exactly.
pub fn deserialize_optional_decimal_from_str<'de, D>(
    deserializer: D,
) -> Result<Option<Decimal>, D::Error>
where
    D: Deserializer<'de>,
{
    Option::<String>::deserialize(deserializer)?
        .filter(|value| !value.is_empty())
        .map(|value| parse_decimal_exact(&value).map_err(D::Error::custom))
        .transpose()
}

/// Deserializes the required PolyBolt crypto TWAP display `value` as a finite decimal.
///
/// Accepts JSON numbers and numeric strings in plain or scientific notation. Rejects missing,
/// null, non-finite numbers, and every non-decimal JSON shape.
pub(crate) fn deserialize_crypto_twap_value<'de, D>(deserializer: D) -> Result<Decimal, D::Error>
where
    D: Deserializer<'de>,
{
    nautilus_core::serialization::decimal::deserialize_json(deserializer)
        .map_err(|e| D::Error::custom(format!("invalid decimal-like `value`: {e}")))
}

/// Serializes a decimal as an exact JSON number token.
pub fn serialize_decimal_as_json_number<S>(
    value: &Decimal,
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    let raw = RawValue::from_string(value.to_string()).map_err(serde::ser::Error::custom)?;
    raw.serialize(serializer)
}

/// Serializes an optional decimal as an exact JSON number token or `null`.
pub fn serialize_optional_decimal_as_json_number<S>(
    value: &Option<Decimal>,
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    match value {
        Some(value) => serialize_decimal_as_json_number(value, serializer),
        None => serializer.serialize_none(),
    }
}

/// Deserializes a Polymarket game ID as an opaque identifier.
///
/// The Gamma API returns the field in several shapes: an integer on
/// `GammaEvent`, a numeric string on most `GammaMarket` records, and a
/// composite `<uuid>:<away>:<home>` string on some sports markets. The value
/// identifies a venue-side fixture and is never used for arithmetic, so it is
/// kept verbatim rather than parsed into a number. Both `null` and `-1` (or
/// `"-1"`) are the "no game" sentinel and map to `None`.
pub fn deserialize_optional_polymarket_game_id<'de, D>(
    deserializer: D,
) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Raw {
        Str(String),
        Num(Number),
    }

    let game_id = match Option::<Raw>::deserialize(deserializer)? {
        None => return Ok(None),
        Some(Raw::Str(value)) => value,
        Some(Raw::Num(value)) => value.to_string(),
    };

    if game_id.is_empty() || game_id == "-1" {
        return Ok(None);
    }

    Ok(Some(game_id))
}

// FNV-1a 64-bit constants (see http://www.isthe.com/chongo/tech/comp/fnv/).
const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0100_0000_01b3;

/// Assigns a [`TradeId`] from the public trade fields and their occurrence in the stream.
///
/// FNV-1a is stable across architectures and crate versions. The 0x1f delimiter distinguishes
/// field boundaries (e.g. `"0.12"` + `"34"` vs `"0.1"` + `"234"`).
/// The first occurrence of each hash has suffix `0`.
#[must_use]
pub fn determine_trade_id(
    asset_id: &str,
    side: PolymarketOrderSide,
    price: &str,
    size: &str,
    timestamp: &str,
    trade_id_suffixes: &mut AHashMap<u64, u32>,
) -> TradeId {
    let side_byte: &[u8] = match side {
        PolymarketOrderSide::Buy => b"B",
        PolymarketOrderSide::Sell => b"S",
    };

    let mut hash = FNV_OFFSET_BASIS;

    for bytes in [
        asset_id.as_bytes(),
        b"\x1f",
        side_byte,
        b"\x1f",
        price.as_bytes(),
        b"\x1f",
        size.as_bytes(),
        b"\x1f",
        timestamp.as_bytes(),
    ] {
        for &b in bytes {
            hash ^= u64::from(b);
            hash = hash.wrapping_mul(FNV_PRIME);
        }
    }

    let suffix = trade_id_suffixes
        .entry(hash)
        .and_modify(|suffix| *suffix += 1)
        .or_default();
    TradeId::new(format!("{hash:016x}-{suffix}"))
}

#[cfg(test)]
mod tests {
    use rstest::rstest;
    use serde::{Deserialize, Serialize};

    use super::*;

    #[rstest]
    fn test_raw_decimal_shapes_and_twap_value() {
        let tokens: Vec<Box<RawValue>> =
            serde_json::from_str(include_str!("../../test_data/decimal_tokens.json")).unwrap();

        let expected = [
            Decimal::from_str_exact("0.1234567890123456789012345678").unwrap(),
            Decimal::from_str_exact("123456789.1234567890123456789").unwrap(),
        ];

        for (token, expected) in tokens.iter().zip(expected) {
            assert_eq!(
                deserialize_decimal_from_json(token.as_ref()).unwrap(),
                expected
            );
            assert_eq!(
                deserialize_crypto_twap_value(token.as_ref()).unwrap(),
                expected
            );
            assert_eq!(
                deserialize_optional_decimal_from_json(token.as_ref()).unwrap(),
                Some(expected)
            );
        }

        assert_eq!(
            deserialize_decimal_from_json_number(tokens[0].as_ref()).unwrap(),
            expected[0]
        );
        assert!(deserialize_decimal_from_json_number(tokens[1].as_ref()).is_err());
        assert_eq!(
            deserialize_optional_decimal_from_json(tokens[3].as_ref()).unwrap(),
            None
        );

        for token in &tokens[2..] {
            assert!(deserialize_decimal_from_json(token.as_ref()).is_err());
            assert!(
                deserialize_crypto_twap_value(token.as_ref())
                    .unwrap_err()
                    .to_string()
                    .contains("`value`")
            );
        }
    }

    #[rstest]
    #[case("1e-28", "0.0000000000000000000000000001")]
    #[case("0.00000000000000000000000000001e1", "0.0000000000000000000000000001")]
    #[case("792281625142643375935439503350e-1", "79228162514264337593543950335")]
    #[case("-12345e-4", "-1.2345")]
    #[case("1.234567890123456789012345678e-1", "0.1234567890123456789012345678")]
    fn test_parse_decimal_exact_scientific(#[case] raw: &str, #[case] expected: &str) {
        assert_eq!(
            parse_decimal_exact(raw).unwrap(),
            Decimal::from_str_exact(expected).unwrap()
        );
    }

    #[rstest]
    #[case("0.12345678901234567890123456789e0")]
    #[case("0.12345678901234567890123456789")]
    #[case("1e-29")]
    #[case("79228162514264337593543950336")]
    #[case("NaN")]
    #[case("Infinity")]
    #[case("--1e0")]
    #[case("1e9223372036854775808")]
    fn test_parse_decimal_exact_rejects_invalid_or_inexact(#[case] raw: &str) {
        assert!(parse_decimal_exact(raw).is_err(), "accepted {raw}");
    }

    #[derive(Debug, Deserialize)]
    struct GameIdHolder {
        #[serde(default, deserialize_with = "deserialize_optional_polymarket_game_id")]
        game_id: Option<String>,
    }

    #[derive(Debug, Serialize, Deserialize)]
    struct JsonDecimalHolder {
        #[serde(
            deserialize_with = "deserialize_decimal_from_json_number",
            serialize_with = "serialize_decimal_as_json_number"
        )]
        value: Decimal,
        #[serde(
            default,
            deserialize_with = "deserialize_optional_decimal_from_json_number",
            serialize_with = "serialize_optional_decimal_as_json_number"
        )]
        optional: Option<Decimal>,
    }

    #[rstest]
    fn test_json_decimal_number_preserves_precision() {
        let json =
            r#"{"value":0.1234567890123456789012345678,"optional":123456789.1234567890123456789}"#;
        let holder: JsonDecimalHolder = serde_json::from_str(json).unwrap();

        assert_eq!(
            holder.value,
            Decimal::from_str_exact("0.1234567890123456789012345678").unwrap()
        );
        assert_eq!(
            holder.optional,
            Some(Decimal::from_str_exact("123456789.1234567890123456789").unwrap())
        );
        assert_eq!(serde_json::to_string(&holder).unwrap(), json);
    }

    #[rstest]
    fn test_optional_json_decimal_number_accepts_null_and_missing() {
        let null: JsonDecimalHolder =
            serde_json::from_str(r#"{"value":1,"optional":null}"#).unwrap();
        let missing: JsonDecimalHolder = serde_json::from_str(r#"{"value":1}"#).unwrap();

        assert_eq!(null.value, Decimal::ONE);
        assert!(null.optional.is_none());
        assert_eq!(missing.value, Decimal::ONE);
        assert!(missing.optional.is_none());
    }

    #[rstest]
    #[case::null(r#"{"game_id": null}"#, None)]
    #[case::missing("{}", None)]
    #[case::empty_string(r#"{"game_id": ""}"#, None)]
    #[case::int_neg_one(r#"{"game_id": -1}"#, None)]
    #[case::str_neg_one(r#"{"game_id": "-1"}"#, None)]
    #[case::int_zero(r#"{"game_id": 0}"#, Some("0"))]
    #[case::str_zero(r#"{"game_id": "0"}"#, Some("0"))]
    #[case::int_value(r#"{"game_id": 1427074}"#, Some("1427074"))]
    #[case::str_value(r#"{"game_id": "1427074"}"#, Some("1427074"))]
    // Some sports markets carry a composite `<uuid>:<away>:<home>` game ID.
    #[case::composite(
        r#"{"game_id": "dd80aae9-52f9-4c7b-a1cf-7b4ab63cd281:STL:TEX"}"#,
        Some("dd80aae9-52f9-4c7b-a1cf-7b4ab63cd281:STL:TEX")
    )]
    #[case::composite_rematch(
        r#"{"game_id": "dd80aae9-52f9-4c7b-a1cf-7b4ab63cd281:DAL:LA:m2"}"#,
        Some("dd80aae9-52f9-4c7b-a1cf-7b4ab63cd281:DAL:LA:m2")
    )]
    // Only -1 is the no-game sentinel, so other negatives stay verbatim
    // rather than collapsing to "no game".
    #[case::int_neg_other(r#"{"game_id": -2}"#, Some("-2"))]
    #[case::str_neg_other(r#"{"game_id": "-2"}"#, Some("-2"))]
    // A numeric ID beyond `i64` must not fail the record it arrived on.
    #[case::int_beyond_i64(r#"{"game_id": 18446744073709551615}"#, Some("18446744073709551615"))]
    fn test_deserialize_optional_polymarket_game_id(
        #[case] payload: &str,
        #[case] expected: Option<&str>,
    ) {
        let holder: GameIdHolder = serde_json::from_str(payload).unwrap();
        assert_eq!(holder.game_id.as_deref(), expected);
    }

    #[rstest]
    fn test_determine_trade_id_is_deterministic() {
        let make_id = || {
            determine_trade_id(
                "asset-1",
                PolymarketOrderSide::Buy,
                "0.5",
                "10",
                "1700000",
                &mut AHashMap::new(),
            )
        };

        let id1 = make_id();
        let id2 = make_id();
        assert_eq!(id1, id2);
    }

    #[rstest]
    fn test_determine_trade_id_differentiates_sides() {
        let make_id = |side| {
            determine_trade_id(
                "asset-1",
                side,
                "0.5",
                "10",
                "1700000",
                &mut AHashMap::new(),
            )
        };

        let buy = make_id(PolymarketOrderSide::Buy);
        let sell = make_id(PolymarketOrderSide::Sell);
        assert_ne!(buy, sell);
    }

    #[rstest]
    fn test_determine_trade_id_field_delimiter_prevents_collision() {
        // "0.12" + "34" would collide with "0.1" + "234" if fields were concatenated
        let make_id = |price, size| {
            determine_trade_id(
                "asset-1",
                PolymarketOrderSide::Buy,
                price,
                size,
                "1700000",
                &mut AHashMap::new(),
            )
        };

        let a = make_id("0.12", "34");
        let b = make_id("0.1", "234");
        assert_ne!(a, b);
    }

    #[rstest]
    fn test_determine_trade_id_format() {
        let side = PolymarketOrderSide::Sell;
        let mut trade_id_suffixes = AHashMap::new();

        let mut make_id = || {
            determine_trade_id(
                "asset-225",
                side,
                "0.01",
                "123.45",
                "1700000000000",
                &mut trade_id_suffixes,
            )
        };

        assert_eq!(make_id().as_str(), "007f43ec998548a8-0");
        assert_eq!(make_id().as_str(), "007f43ec998548a8-1");
    }

    #[rstest]
    #[case(
        Some("v1"),
        "1356938545749799165119972480570561420155507632800475359837393562592731987968",
        true
    )]
    #[case(
        Some("v2"),
        "452312848583266388373324160190187140051835877600158453279131187530910662656",
        true
    )]
    #[case(
        Some("v2"),
        "904625697166532776746648320380374280103671755200316906558262375061821325312",
        true
    )]
    #[case(
        Some("v2"),
        "1356938545749799165119972480570561420155507632800475359837393562592731987968",
        false
    )]
    #[case(Some("v2"), "invalid", false)]
    #[case(None, "1", false)]
    #[case(Some("unknown"), "1", false)]
    fn test_execution_protocol_and_product_boundary(
        #[case] version: Option<&str>,
        #[case] asset_id: &str,
        #[case] supported: bool,
    ) {
        assert_eq!(
            validate_execution_market(version, asset_id).is_ok(),
            supported
        );
    }
}
