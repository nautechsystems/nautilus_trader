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

//! Query parameter builders for Lighter REST endpoints.
//!
//! Trade and account order queries send `authorization`, or legacy `auth` when unset,
//! in the HTTP Authorization header. Serialization omits both fields.

use derive_builder::Builder;
use nautilus_core::string::secret::SecretString;
use serde::{Deserialize, Serialize};
use strum::{AsRefStr, EnumString};
use zeroize::Zeroize;

use crate::common::enums::{
    LighterCandleResolution, LighterFundingResolution, LighterOrderBookFilter, LighterTradeType,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LighterTxLookup {
    Hash,
    SequenceIndex,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Builder)]
pub struct LighterTxQuery {
    pub by: LighterTxLookup,
    pub value: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, Builder)]
#[builder(setter(strip_option), default)]
pub struct LighterOrderBooksQuery {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub market_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filter: Option<LighterOrderBookFilter>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, Builder)]
#[builder(setter(strip_option), default)]
pub struct LighterOrderBookDetailsQuery {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub market_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filter: Option<LighterOrderBookFilter>,
}

/// Filters and pagination for `GET /api/v1/events`.
///
/// The venue accepts up to 50 positive IDs in either `event_ids` or `market_ids`.
/// `start_from` includes and `start_before` excludes events with matching `start_at` values.
/// Both time bounds use Unix milliseconds.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, Builder)]
#[builder(setter(strip_option), default)]
pub struct LighterEventsQuery {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active: Option<bool>,
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        serialize_with = "serialize_ids",
        deserialize_with = "deserialize_ids"
    )]
    pub event_ids: Vec<i64>,
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        serialize_with = "serialize_ids",
        deserialize_with = "deserialize_ids"
    )]
    pub market_ids: Vec<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub creator_account_index: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub event_kind: Option<LighterEventKind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_from: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_before: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sort: Option<LighterEventSortBy>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order: Option<LighterEventSortDirection>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cursor: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<u16>,
}

/// Event recurrence category for binary options discovery.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass_enum(module = "nautilus_trader.adapters.lighter")
)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(
        eq,
        eq_int,
        module = "nautilus_trader.adapters.lighter",
        from_py_object,
        rename_all = "SCREAMING_SNAKE_CASE",
    )
)]
pub enum LighterEventKind {
    /// Single-occurrence event.
    OneOff,
    /// Recurring series event, such as rolling Up/Down windows.
    Recurrent,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LighterEventSortBy {
    Id,
    StartAt,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LighterEventSortDirection {
    Asc,
    Desc,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Builder)]
pub struct LighterOrderBookOrdersQuery {
    pub market_id: i64,
    pub limit: u16,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Builder)]
pub struct LighterRecentTradesQuery {
    pub market_id: i64,
    pub limit: u16,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Builder)]
#[builder(setter(strip_option))]
pub struct LighterCandlesQuery {
    pub market_id: i64,
    pub resolution: LighterCandleResolution,
    pub start_timestamp: i64,
    pub end_timestamp: i64,
    pub count_back: i64,
    #[builder(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub set_timestamp_to_end: Option<bool>,
    #[builder(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub merge_mark_price: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Builder)]
#[builder(setter(strip_option))]
pub struct LighterFundingsQuery {
    pub market_id: i64,
    pub resolution: LighterFundingResolution,
    pub start_timestamp: i64,
    pub end_timestamp: i64,
    pub count_back: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Builder)]
#[builder(setter(strip_option))]
pub struct LighterTradesQuery {
    #[builder(default)]
    #[builder(setter(into, strip_option))]
    #[serde(skip_serializing)]
    pub authorization: Option<SecretString>,
    #[builder(default)]
    #[builder(setter(into, strip_option))]
    #[serde(skip_serializing)]
    pub auth: Option<SecretString>,
    #[builder(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub market_id: Option<i64>,
    #[builder(default)]
    #[serde(
        rename = "market_type",
        default,
        skip_serializing_if = "Vec::is_empty",
        serialize_with = "serialize_trade_market_types",
        deserialize_with = "deserialize_trade_market_types"
    )]
    pub market_types: Vec<LighterTradeMarketType>,
    #[builder(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_index: Option<i64>,
    #[builder(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_index: Option<i64>,
    /// Venue gives this precedence over [`Self::order_index`]; use for indexes above `i64::MAX`.
    #[builder(default)]
    #[builder(setter(into, strip_option))]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_index_str: Option<String>,
    #[builder(default)]
    #[builder(setter(into, strip_option))]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skip_ask_order_id: Option<String>,
    #[builder(default)]
    #[builder(setter(into, strip_option))]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skip_bid_order_id: Option<String>,
    #[builder(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub integrator_account_index: Option<i64>,
    #[builder(default)]
    pub sort_by: LighterTradeSortBy,
    #[builder(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sort_dir: Option<LighterSortDirection>,
    #[builder(default)]
    #[builder(setter(into, strip_option))]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    #[builder(default)]
    #[serde(rename = "from")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from_timestamp: Option<i64>,
    #[builder(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ask_filter: Option<i8>,
    #[builder(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<LighterTradeRole>,
    #[builder(default)]
    #[serde(rename = "type")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trade_type: Option<LighterTradeQueryType>,
    #[builder(default = "100")]
    pub limit: u16,
    #[builder(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub aggregate: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Builder)]
#[builder(setter(strip_option))]
pub struct LighterAccountOrdersQuery {
    #[builder(default)]
    #[builder(setter(into, strip_option))]
    #[serde(skip_serializing)]
    pub authorization: Option<SecretString>,
    #[builder(default)]
    #[builder(setter(into, strip_option))]
    #[serde(skip_serializing)]
    pub auth: Option<SecretString>,
    pub account_index: i64,
    /// Client order indexes encoded as one to 20 comma-separated values.
    #[serde(
        serialize_with = "serialize_client_order_indexes",
        deserialize_with = "deserialize_client_order_indexes"
    )]
    pub client_order_indexes: Vec<i64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, Builder)]
pub struct LighterNextNonceQuery {
    pub account_index: i64,
    pub api_key_index: u8,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Builder)]
#[builder(setter(strip_option))]
pub struct LighterMakerOnlyApiKeysQuery {
    #[builder(default)]
    #[builder(setter(into, strip_option))]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub authorization: Option<SecretString>,
    #[builder(default)]
    #[builder(setter(into, strip_option))]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth: Option<SecretString>,
    pub account_index: i64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LighterAccountLookup {
    #[default]
    Index,
    L1Address,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Builder)]
#[builder(setter(strip_option))]
pub struct LighterAccountQuery {
    pub by: LighterAccountLookup,
    pub value: String,
    #[builder(default)]
    #[builder(setter(into, strip_option))]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    #[builder(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_only: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Builder)]
#[builder(setter(strip_option))]
pub struct LighterAccountActiveOrdersQuery {
    #[builder(default)]
    #[builder(setter(into, strip_option))]
    #[serde(skip_serializing)]
    pub authorization: Option<SecretString>,
    #[builder(default)]
    #[builder(setter(into, strip_option))]
    #[serde(skip_serializing)]
    pub auth: Option<SecretString>,
    pub account_index: i64,
    pub market_id: i64,
    #[builder(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub market_type: Option<LighterOrderMarketType>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Builder)]
#[builder(setter(strip_option))]
pub struct LighterAccountInactiveOrdersQuery {
    #[builder(default)]
    #[builder(setter(into, strip_option))]
    #[serde(skip_serializing)]
    pub authorization: Option<SecretString>,
    #[builder(default)]
    #[builder(setter(into, strip_option))]
    #[serde(skip_serializing)]
    pub auth: Option<SecretString>,
    pub account_index: i64,
    #[builder(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub market_id: Option<i64>,
    #[builder(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub market_type: Option<LighterOrderMarketType>,
    #[builder(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ask_filter: Option<i8>,
    #[builder(default)]
    #[builder(setter(into, strip_option))]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub between_timestamps: Option<String>,
    #[builder(default)]
    #[builder(setter(into, strip_option))]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    pub limit: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LighterOrderMarketType {
    All,
    Perp,
    Spot,
    #[serde(rename = "bo")]
    BinaryOptions,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, AsRefStr, EnumString)]
#[strum(serialize_all = "lowercase")]
pub enum LighterTradeMarketType {
    All,
    Perp,
    Spot,
    #[strum(serialize = "bo")]
    BinaryOptions,
}

macro_rules! impl_auth_query_zeroize {
    ($type:ident) => {
        impl Zeroize for $type {
            fn zeroize(&mut self) {
                self.authorization.zeroize();
                self.auth.zeroize();
            }
        }
    };
}

impl_auth_query_zeroize!(LighterTradesQuery);
impl_auth_query_zeroize!(LighterMakerOnlyApiKeysQuery);
impl_auth_query_zeroize!(LighterAccountActiveOrdersQuery);
impl_auth_query_zeroize!(LighterAccountInactiveOrdersQuery);
impl_auth_query_zeroize!(LighterAccountOrdersQuery);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LighterTradeSortBy {
    BlockHeight,
    Timestamp,
    #[default]
    TradeId,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LighterSortDirection {
    #[default]
    Desc,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LighterTradeRole {
    #[default]
    All,
    Maker,
    Taker,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LighterTradeQueryType {
    #[default]
    All,
    Trade,
    Liquidation,
    Deleverage,
    MarketSettlement,
}

impl TryFrom<LighterTradeType> for LighterTradeQueryType {
    type Error = anyhow::Error;

    fn try_from(value: LighterTradeType) -> Result<Self, Self::Error> {
        match value {
            LighterTradeType::Trade => Ok(Self::Trade),
            LighterTradeType::Liquidation => Ok(Self::Liquidation),
            LighterTradeType::Deleverage => Ok(Self::Deleverage),
            LighterTradeType::MarketSettlement => Ok(Self::MarketSettlement),
            LighterTradeType::Other => Err(anyhow::anyhow!(
                "Lighter trade type `{value}` has no trade query filter",
            )),
        }
    }
}

impl Default for LighterTradesQuery {
    fn default() -> Self {
        Self {
            authorization: None,
            auth: None,
            market_id: None,
            market_types: Vec::new(),
            account_index: None,
            order_index: None,
            order_index_str: None,
            skip_ask_order_id: None,
            skip_bid_order_id: None,
            integrator_account_index: None,
            sort_by: LighterTradeSortBy::default(),
            sort_dir: None,
            cursor: None,
            from_timestamp: None,
            ask_filter: None,
            role: None,
            trade_type: None,
            limit: 100,
            aggregate: None,
        }
    }
}

fn serialize_trade_market_types<S>(
    market_types: &[LighterTradeMarketType],
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    let joined = market_types
        .iter()
        .map(AsRef::as_ref)
        .collect::<Vec<_>>()
        .join(",");
    serializer.serialize_str(&joined)
}

fn deserialize_trade_market_types<'de, D>(
    deserializer: D,
) -> Result<Vec<LighterTradeMarketType>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    String::deserialize(deserializer)?
        .split(',')
        .map(str::parse)
        .collect::<Result<_, _>>()
        .map_err(serde::de::Error::custom)
}

fn serialize_client_order_indexes<S>(values: &[i64], serializer: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    validate_client_order_indexes(values).map_err(serde::ser::Error::custom)?;
    serialize_ids(values, serializer)
}

fn serialize_ids<S>(values: &[i64], serializer: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    let joined = values
        .iter()
        .map(i64::to_string)
        .collect::<Vec<_>>()
        .join(",");
    serializer.serialize_str(&joined)
}

fn deserialize_client_order_indexes<'de, D>(deserializer: D) -> Result<Vec<i64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let values = deserialize_ids(deserializer)?;
    validate_client_order_indexes(&values).map_err(serde::de::Error::custom)?;
    Ok(values)
}

fn deserialize_ids<'de, D>(deserializer: D) -> Result<Vec<i64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    String::deserialize(deserializer)?
        .split(',')
        .map(str::parse::<i64>)
        .collect::<Result<Vec<_>, _>>()
        .map_err(serde::de::Error::custom)
}

pub(crate) fn validate_client_order_indexes(values: &[i64]) -> Result<(), String> {
    if (1..=20).contains(&values.len()) {
        Ok(())
    } else {
        Err(format!(
            "client_order_indexes must contain between 1 and 20 values, was {}",
            values.len()
        ))
    }
}

#[cfg(test)]
mod tests {

    use rstest::rstest;

    use super::*;

    #[rstest]
    fn test_binary_option_events_query_serializes_filters_and_pagination() {
        let query = LighterEventsQuery {
            tag: Some("eth-updown-15m".to_string()),
            active: Some(false),
            event_ids: vec![11, 27],
            creator_account_index: Some(13),
            event_kind: Some(LighterEventKind::Recurrent),
            start_from: Some(1_792_436_400_000),
            start_before: Some(1_792_451_700_000),
            sort: Some(LighterEventSortBy::StartAt),
            order: Some(LighterEventSortDirection::Asc),
            cursor: Some(704),
            limit: Some(25),
            ..Default::default()
        };

        let wire = serde_json::to_value(&query).unwrap();

        assert_eq!(
            wire,
            serde_json::json!({
                "tag": "eth-updown-15m",
                "active": false,
                "event_ids": "11,27",
                "creator_account_index": 13,
                "event_kind": "recurrent",
                "start_from": 1_792_436_400_000_i64,
                "start_before": 1_792_451_700_000_i64,
                "sort": "start_at",
                "order": "asc",
                "cursor": 704,
                "limit": 25
            })
        );
        assert_eq!(
            serde_json::from_value::<LighterEventsQuery>(wire).unwrap(),
            query
        );
        assert_eq!(
            serde_json::to_value(LighterEventsQuery {
                market_ids: vec![42_018, 31_422],
                ..Default::default()
            })
            .unwrap(),
            serde_json::json!({"market_ids": "42018,31422"})
        );
    }

    #[rstest]
    fn test_binary_option_order_market_type_serializes_to_bo() {
        assert_eq!(
            serde_json::to_value(LighterOrderMarketType::BinaryOptions).unwrap(),
            serde_json::json!("bo")
        );
    }

    #[rstest]
    fn test_order_books_query_serializes_filter() {
        let query = LighterOrderBooksQuery {
            market_id: Some(0),
            filter: Some(LighterOrderBookFilter::Perp),
        };

        let value = serde_json::to_value(query).unwrap();

        assert_eq!(value["market_id"], 0);
        assert_eq!(value["filter"], "perp");
    }

    #[rstest]
    fn test_order_book_orders_query_serializes_widened_market_id() {
        let query = LighterOrderBookOrdersQueryBuilder::default()
            .market_id(40_000)
            .limit(10)
            .build()
            .unwrap();

        let value = serde_json::to_value(query).unwrap();

        assert_eq!(value["market_id"], 40_000);
        assert_eq!(value["limit"], 10);
    }

    #[rstest]
    fn test_order_book_details_query_serializes_filter() {
        let query = LighterOrderBookDetailsQueryBuilder::default()
            .market_id(1)
            .filter(LighterOrderBookFilter::Spot)
            .build()
            .unwrap();

        let value = serde_json::to_value(query).unwrap();

        assert_eq!(value["market_id"], 1);
        assert_eq!(value["filter"], "spot");
    }

    #[rstest]
    fn test_trades_query_renames_type_and_from() {
        let query = LighterTradesQueryBuilder::default()
            .market_id(0)
            .from_timestamp(1_700_000_000_000)
            .trade_type(LighterTradeQueryType::MarketSettlement)
            .limit(50)
            .build()
            .unwrap();

        let value = serde_json::to_value(query).unwrap();

        assert_eq!(value["sort_by"], "trade_id");
        assert_eq!(value["from"], 1_700_000_000_000_i64);
        assert_eq!(value["type"], "market-settlement");
        assert_eq!(value["limit"], 50);
    }

    #[rstest]
    fn test_candles_query_serializes_resolution_and_timestamp_mode() {
        let mut query = LighterCandlesQueryBuilder::default()
            .market_id(0)
            .resolution(LighterCandleResolution::OneMinute)
            .start_timestamp(1_700_000_000_000)
            .end_timestamp(1_700_000_060_000)
            .count_back(500)
            .set_timestamp_to_end(false)
            .build()
            .unwrap();

        let value = serde_json::to_value(&query).unwrap();

        assert_eq!(value["market_id"], 0);
        assert_eq!(value["resolution"], "1m");
        assert_eq!(value["start_timestamp"], 1_700_000_000_000_i64);
        assert_eq!(value["end_timestamp"], 1_700_000_060_000_i64);
        assert_eq!(value["count_back"], 500);
        assert_eq!(value["set_timestamp_to_end"], false);
        assert!(value.get("merge_mark_price").is_none());

        query.merge_mark_price = Some(true);
        assert_eq!(
            serde_json::to_value(query).unwrap()["merge_mark_price"],
            true
        );
    }

    #[rstest]
    fn test_fundings_query_serializes_resolution() {
        let query = LighterFundingsQueryBuilder::default()
            .market_id(0)
            .resolution(LighterFundingResolution::OneHour)
            .start_timestamp(1_700_000_000_000)
            .end_timestamp(1_700_003_600_000)
            .count_back(100)
            .build()
            .unwrap();

        let value = serde_json::to_value(query).unwrap();

        assert_eq!(value["market_id"], 0);
        assert_eq!(value["resolution"], "1h");
        assert_eq!(value["start_timestamp"], 1_700_000_000_000_i64);
        assert_eq!(value["end_timestamp"], 1_700_003_600_000_i64);
        assert_eq!(value["count_back"], 100);
    }

    #[rstest]
    fn test_order_book_orders_query_serializes_required_fields() {
        let query = LighterOrderBookOrdersQuery {
            market_id: 0,
            limit: 25,
        };

        let value = serde_json::to_value(query).unwrap();

        assert_eq!(value["market_id"], 0);
        assert_eq!(value["limit"], 25);
    }

    #[rstest]
    fn test_recent_trades_query_serializes_required_fields() {
        let query = LighterRecentTradesQueryBuilder::default()
            .market_id(1)
            .limit(10)
            .build()
            .unwrap();

        let value = serde_json::to_value(query).unwrap();

        assert_eq!(value["market_id"], 1);
        assert_eq!(value["limit"], 10);
    }

    #[rstest]
    fn test_trades_query_serializes_optional_filters() {
        let mut query = LighterTradesQuery {
            authorization: Some(SecretString::from("bearer-token")),
            auth: Some(SecretString::from("auth-token")),
            market_id: Some(0),
            market_types: vec![
                LighterTradeMarketType::Perp,
                LighterTradeMarketType::BinaryOptions,
            ],
            account_index: Some(1234),
            order_index: Some(5678),
            order_index_str: Some("18446744073709551615".to_string()),
            skip_ask_order_id: Some("18446744073709551614".to_string()),
            skip_bid_order_id: Some("18446744073709551613".to_string()),
            integrator_account_index: Some(723_813),
            sort_by: LighterTradeSortBy::Timestamp,
            sort_dir: Some(LighterSortDirection::Desc),
            cursor: Some("cursor-1".to_string()),
            from_timestamp: Some(1_700_000_000_000),
            ask_filter: Some(1),
            role: Some(LighterTradeRole::Maker),
            trade_type: Some(
                LighterTradeQueryType::try_from(LighterTradeType::Liquidation).unwrap(),
            ),
            limit: 75,
            aggregate: Some(true),
        };

        let value = serde_json::to_value(&query).unwrap();
        let debug = format!("{query:?}");

        assert!(value.get("authorization").is_none());
        assert!(value.get("auth").is_none());
        assert_eq!(value["market_id"], 0);
        assert_eq!(value["market_type"], "perp,bo");
        assert_eq!(
            serde_json::from_value::<LighterTradesQuery>(value.clone())
                .unwrap()
                .market_types,
            query.market_types
        );
        assert_eq!(value["account_index"], 1234);
        assert_eq!(value["order_index"], 5678);
        assert_eq!(value["order_index_str"], "18446744073709551615");
        assert_eq!(value["skip_ask_order_id"], "18446744073709551614");
        assert_eq!(value["skip_bid_order_id"], "18446744073709551613");
        assert_eq!(value["integrator_account_index"], 723_813);
        assert_eq!(value["sort_by"], "timestamp");
        assert_eq!(value["sort_dir"], "desc");
        assert_eq!(value["cursor"], "cursor-1");
        assert_eq!(value["from"], 1_700_000_000_000_i64);
        assert_eq!(value["ask_filter"], 1);
        assert_eq!(value["role"], "maker");
        assert_eq!(value["type"], "liquidation");
        assert_eq!(value["limit"], 75);
        assert_eq!(value["aggregate"], true);
        assert!(!debug.contains("bearer-token"));
        assert!(!debug.contains("auth-token"));

        query.zeroize();
        assert!(query.authorization.is_none());
        assert!(query.auth.is_none());
    }

    #[rstest]
    fn test_trades_query_omits_announced_filters_when_unset() {
        let query = LighterTradesQuery::default();

        let value = serde_json::to_value(query).unwrap();

        assert_eq!(
            value,
            serde_json::json!({"sort_by": "trade_id", "limit": 100})
        );
    }

    #[rstest]
    fn test_trade_sort_direction_rejects_ascending() {
        assert!(serde_json::from_value::<LighterSortDirection>("asc".into()).is_err());
    }

    #[rstest]
    #[case::single(vec![42], "42")]
    #[case::multiple(vec![42, 43, 44], "42,43,44")]
    fn test_account_orders_query_serializes_client_order_indexes(
        #[case] indexes: Vec<i64>,
        #[case] expected: &str,
    ) {
        let query = LighterAccountOrdersQueryBuilder::default()
            .authorization("bearer-token")
            .account_index(123)
            .client_order_indexes(indexes.clone())
            .build()
            .unwrap();

        let value = serde_json::to_value(&query).unwrap();
        let decoded: LighterAccountOrdersQuery = serde_json::from_value(value.clone()).unwrap();

        assert!(value.get("authorization").is_none());
        assert_eq!(value["account_index"], 123);
        assert_eq!(value["client_order_indexes"], expected);
        assert!(value.get("auth").is_none());
        assert_eq!(decoded.client_order_indexes, indexes);
    }

    #[rstest]
    #[case::empty(vec![])]
    #[case::too_many((1..=21).collect::<Vec<i64>>())]
    fn test_account_orders_query_rejects_invalid_index_counts(#[case] indexes: Vec<i64>) {
        let query = LighterAccountOrdersQueryBuilder::default()
            .account_index(123)
            .client_order_indexes(indexes)
            .build()
            .unwrap();

        assert!(serde_json::to_value(query).is_err());
    }

    #[rstest]
    #[case::empty("")]
    #[case::too_many((1..=21).map(|index| index.to_string()).collect::<Vec<_>>().join(","))]
    fn test_account_orders_query_rejects_invalid_index_count_deserialization(
        #[case] indexes: String,
    ) {
        let value = serde_json::json!({
            "account_index": 123,
            "client_order_indexes": indexes,
        });

        assert!(serde_json::from_value::<LighterAccountOrdersQuery>(value).is_err());
    }

    #[rstest]
    fn test_account_active_orders_query_serializes_required_fields() {
        let mut query = LighterAccountActiveOrdersQueryBuilder::default()
            .auth("auth-token")
            .account_index(123)
            .market_id(0)
            .build()
            .unwrap();

        let value = serde_json::to_value(&query).unwrap();

        assert_eq!(
            value,
            serde_json::json!({"account_index": 123, "market_id": 0})
        );

        query.market_type = Some(LighterOrderMarketType::Spot);
        assert_eq!(serde_json::to_value(query).unwrap()["market_type"], "spot");
    }

    #[rstest]
    fn test_account_inactive_orders_query_serializes_optional_filters() {
        let query = LighterAccountInactiveOrdersQueryBuilder::default()
            .authorization("bearer-token")
            .account_index(123)
            .market_id(0)
            .market_type(LighterOrderMarketType::Perp)
            .ask_filter(1)
            .between_timestamps("1700000000-1700003600")
            .cursor("cursor-1")
            .limit(50)
            .build()
            .unwrap();

        let value = serde_json::to_value(query).unwrap();

        assert!(value.get("authorization").is_none());
        assert_eq!(value["account_index"], 123);
        assert_eq!(value["market_id"], 0);
        assert_eq!(value["market_type"], "perp");
        assert_eq!(value["ask_filter"], 1);
        assert_eq!(value["between_timestamps"], "1700000000-1700003600",);
        assert_eq!(value["cursor"], "cursor-1");
        assert_eq!(value["limit"], 50);
        assert!(value.get("auth").is_none());
    }

    #[rstest]
    #[case::trade(LighterTradeType::Trade, Some(LighterTradeQueryType::Trade))]
    #[case::liquidation(
        LighterTradeType::Liquidation,
        Some(LighterTradeQueryType::Liquidation)
    )]
    #[case::deleverage(LighterTradeType::Deleverage, Some(LighterTradeQueryType::Deleverage))]
    #[case::market_settlement(
        LighterTradeType::MarketSettlement,
        Some(LighterTradeQueryType::MarketSettlement)
    )]
    #[case::other(LighterTradeType::Other, None)]
    fn test_trade_query_type_try_from_trade_type(
        #[case] trade_type: LighterTradeType,
        #[case] expected: Option<LighterTradeQueryType>,
    ) {
        assert_eq!(LighterTradeQueryType::try_from(trade_type).ok(), expected);
    }
}
