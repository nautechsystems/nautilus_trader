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

//! Data models for Kraken Futures HTTP API responses.

use ahash::AHashMap;
use nautilus_core::{UnixNanos, datetime::unix_nanos_to_iso8601_millis};
use nautilus_model::{enums::TimeInForce, identifiers::VenueOrderId};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::value::RawValue;

use crate::{
    common::{
        enums::{
            KrakenApiResult, KrakenFillType, KrakenFuturesHistoryDirection,
            KrakenFuturesHistoryOrderType, KrakenFuturesOrderEventType,
            KrakenFuturesOrderLifecycleStatus, KrakenFuturesOrderStatus, KrakenFuturesOrderType,
            KrakenInstrumentType, KrakenOrderSide, KrakenPositionSide, KrakenSendStatus,
            KrakenTriggerSide, KrakenTriggerSignal,
        },
        serialization::{
            decimal, decimal_map, deserialize_decimal_pair, optional_decimal,
            optional_decimal_or_empty,
        },
    },
    http::error::KrakenHttpError,
};

// Futures Instruments Models

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FuturesMarginLevel {
    /// Number of contracts (for inverse futures) or notional units (for flexible futures).
    /// The field name varies: `contracts` for inverse, `numNonContractUnits` for flexible.
    #[serde(alias = "numNonContractUnits", default, with = "decimal")]
    pub contracts: Decimal,
    #[serde(with = "decimal")]
    pub initial_margin: Decimal,
    #[serde(with = "decimal")]
    pub maintenance_margin: Decimal,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FuturesInstrument {
    pub symbol: String,
    #[serde(rename = "type")]
    pub instrument_type: KrakenInstrumentType,
    /// Only present for inverse futures, not for flexible futures.
    #[serde(default)]
    pub underlying: Option<String>,
    #[serde(with = "decimal")]
    pub tick_size: Decimal,
    #[serde(with = "decimal")]
    pub contract_size: Decimal,
    pub tradeable: bool,
    #[serde(default, with = "optional_decimal")]
    pub impact_mid_size: Option<Decimal>,
    #[serde(default, with = "optional_decimal")]
    pub max_position_size: Option<Decimal>,
    pub opening_date: String,
    pub margin_levels: Vec<FuturesMarginLevel>,
    #[serde(default)]
    pub funding_rate_coefficient: Option<i32>,
    #[serde(default, with = "optional_decimal")]
    pub max_relative_funding_rate: Option<Decimal>,
    #[serde(default)]
    pub isin: Option<String>,
    pub contract_value_trade_precision: i32,
    pub post_only: bool,
    /// Maker Protection hold window in milliseconds for this market.
    ///
    /// Only present when the venue has Maker Protection configured for the
    /// market; absent means no hold (treat the same as zero).
    #[serde(default)]
    pub maker_protection_millis: Option<i64>,
    #[serde(default)]
    pub fee_schedule_uid: Option<String>,
    pub mtf: bool,
    pub base: String,
    pub quote: String,
    pub pair: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FuturesInstrumentsResponse {
    pub result: KrakenApiResult,
    pub instruments: Vec<FuturesInstrument>,
}

// Futures Ticker Models

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FuturesTicker {
    pub symbol: String,
    #[serde(default, with = "optional_decimal")]
    pub last: Option<Decimal>,
    #[serde(default)]
    pub last_time: Option<String>,
    #[serde(default)]
    pub tag: String,
    #[serde(default)]
    pub pair: String,
    #[serde(default, with = "optional_decimal")]
    pub mark_price: Option<Decimal>,
    #[serde(default, with = "optional_decimal")]
    pub bid: Option<Decimal>,
    #[serde(default, with = "optional_decimal")]
    pub bid_size: Option<Decimal>,
    #[serde(default, with = "optional_decimal")]
    pub ask: Option<Decimal>,
    #[serde(default, with = "optional_decimal")]
    pub ask_size: Option<Decimal>,
    #[serde(rename = "vol24h", default, with = "optional_decimal")]
    pub vol_24h: Option<Decimal>,
    #[serde(default, with = "optional_decimal")]
    pub volume_quote: Option<Decimal>,
    #[serde(default, with = "optional_decimal")]
    pub open_interest: Option<Decimal>,
    #[serde(rename = "open24h", default, with = "optional_decimal")]
    pub open_24h: Option<Decimal>,
    #[serde(rename = "high24h", default, with = "optional_decimal")]
    pub high_24h: Option<Decimal>,
    #[serde(rename = "low24h", default, with = "optional_decimal")]
    pub low_24h: Option<Decimal>,
    #[serde(default, with = "optional_decimal")]
    pub last_size: Option<Decimal>,
    #[serde(default, with = "optional_decimal")]
    pub funding_rate: Option<Decimal>,
    #[serde(default, with = "optional_decimal")]
    pub funding_rate_prediction: Option<Decimal>,
    #[serde(default)]
    pub suspended: bool,
    #[serde(default, with = "optional_decimal")]
    pub index_price: Option<Decimal>,
    #[serde(default)]
    pub post_only: bool,
    #[serde(rename = "change24h", default, with = "optional_decimal")]
    pub change_24h: Option<Decimal>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FuturesTickersResponse {
    pub result: KrakenApiResult,
    #[serde(default)]
    pub server_time: Option<String>,
    pub tickers: Vec<FuturesTicker>,
}

// Futures Order Book Models

/// A `[price, qty]` pair from the Kraken Futures orderbook endpoint.
#[derive(Clone, Debug, Serialize)]
pub struct FuturesOrderBookLevel {
    #[serde(serialize_with = "decimal::serialize")]
    pub price: Decimal,
    #[serde(serialize_with = "decimal::serialize")]
    pub qty: Decimal,
}

impl<'de> serde::Deserialize<'de> for FuturesOrderBookLevel {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let arr = deserialize_decimal_pair(deserializer)?;
        Ok(Self {
            price: arr.0,
            qty: arr.1,
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FuturesOrderBookData {
    pub bids: Vec<FuturesOrderBookLevel>,
    pub asks: Vec<FuturesOrderBookLevel>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FuturesOrderBookResponse {
    pub result: KrakenApiResult,
    pub order_book: FuturesOrderBookData,
    #[serde(default)]
    pub server_time: Option<String>,
}

// Futures Historical Funding Rates Models

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FuturesHistoricalFundingRate {
    pub timestamp: String,
    #[serde(with = "decimal")]
    pub relative_funding_rate: Decimal,
    #[serde(with = "decimal")]
    pub funding_rate: Decimal,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FuturesHistoricalFundingRatesResponse {
    pub result: KrakenApiResult,
    pub rates: Vec<FuturesHistoricalFundingRate>,
}

// Futures OHLC (Candles) Models

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FuturesCandle {
    pub time: i64,
    pub open: String,
    pub high: String,
    pub low: String,
    pub close: String,
    pub volume: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FuturesCandlesResponse {
    pub candles: Vec<FuturesCandle>,
}

// Futures Open Orders Models

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FuturesOpenOrder {
    #[serde(rename = "order_id")]
    pub order_id: String,
    pub symbol: String,
    pub side: KrakenOrderSide,
    pub order_type: KrakenFuturesOrderType,
    #[serde(default, with = "optional_decimal")]
    pub limit_price: Option<Decimal>,
    #[serde(default, with = "optional_decimal")]
    pub stop_price: Option<Decimal>,
    #[serde(default, with = "optional_decimal")]
    pub unfilled_size: Option<Decimal>,
    pub received_time: String,
    pub status: KrakenFuturesOrderStatus,
    #[serde(with = "decimal")]
    pub filled_size: Decimal,
    #[serde(default)]
    pub reduce_only: Option<bool>,
    pub last_update_time: String,
    #[serde(default)]
    pub trigger_signal: Option<KrakenTriggerSignal>,
    /// The client order ID under the key the open-orders API documents.
    #[serde(rename = "cliOrdId", default)]
    pub cli_ord_id: Option<String>,
    /// The client order ID under the snake-case key the WebSocket feeds use, read as well since the
    /// key the REST response carries is not verified against the live venue.
    #[serde(rename = "cli_ord_id", default)]
    pub cli_ord_id_snake_case: Option<String>,
}

impl FuturesOpenOrder {
    /// The client order ID under whichever key the response carries.
    #[must_use]
    pub fn client_order_id(&self) -> Option<&str> {
        self.cli_ord_id
            .as_deref()
            .or(self.cli_ord_id_snake_case.as_deref())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FuturesOpenOrdersResponse {
    pub result: KrakenApiResult,
    #[serde(default)]
    pub server_time: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub open_orders: Vec<FuturesOpenOrder>,
}

// Futures Orders Status Models (/orders/status)

/// Order body returned by the `/orders/status` endpoint.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FuturesCachedOrder {
    pub order_id: String,
    #[serde(default)]
    pub cli_ord_id: Option<String>,
    pub symbol: String,
    pub side: KrakenOrderSide,
    #[serde(default, with = "optional_decimal")]
    pub quantity: Option<Decimal>,
    #[serde(default, with = "optional_decimal")]
    pub filled: Option<Decimal>,
    #[serde(default, with = "optional_decimal")]
    pub limit_price: Option<Decimal>,
    #[serde(default)]
    pub reduce_only: bool,
    pub timestamp: String,
    pub last_update_timestamp: String,
}

/// A single order status entry returned by the `/orders/status` endpoint.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FuturesOrderStatusDetails {
    pub order: FuturesCachedOrder,
    pub status: KrakenFuturesOrderLifecycleStatus,
    #[serde(default)]
    pub update_reason: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
}

/// Response from the Kraken Futures `/orders/status` endpoint, which reports
/// orders open or with a fill/cancel event in the last 5 seconds.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FuturesOrdersStatusResponse {
    pub result: KrakenApiResult,
    #[serde(default)]
    pub server_time: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub orders: Vec<FuturesOrderStatusDetails>,
}

// Futures Order Events Models

/// Wrapper for an order event containing the order data and event type.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FuturesOrderEventWrapper {
    pub order: FuturesOrderEvent,
    #[serde(rename = "type")]
    pub event_type: KrakenFuturesOrderEventType,
    #[serde(default, with = "optional_decimal")]
    pub reduced_quantity: Option<Decimal>,
    /// When the event happened, in milliseconds; see [`SkippedHistoryRow::event_ms`].
    #[serde(skip)]
    pub event_ms: i64,
    /// How far the state this row describes is known to reach, in milliseconds, which an unread
    /// row of the order must be older than for the state to stand. A cancel or reject closes the
    /// order at its event. Any other row can describe the order as it stood before the event, as a
    /// refused edit does, so it counts from the earlier of the event and the order's own stamp.
    #[serde(skip)]
    pub state_ms: i64,
}

/// The actual order data within an order event.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FuturesOrderEvent {
    pub order_id: String,
    #[serde(default)]
    pub cli_ord_id: Option<String>,
    #[serde(rename = "type")]
    pub order_type: KrakenFuturesOrderType,
    pub symbol: String,
    pub side: KrakenOrderSide,
    #[serde(with = "decimal")]
    pub quantity: Decimal,
    #[serde(with = "decimal")]
    pub filled: Decimal,
    #[serde(default, with = "optional_decimal")]
    pub limit_price: Option<Decimal>,
    #[serde(default, with = "optional_decimal")]
    pub stop_price: Option<Decimal>,
    pub timestamp: String,
    pub last_update_timestamp: String,
    #[serde(default)]
    pub reduce_only: bool,
    pub time_in_force: TimeInForce,
    pub post_only: bool,
}

/// Order events in the shape the readers consume, built from [`FuturesOrderHistoryResponse`].
///
/// This is a projection, not a wire type: a page is decoded as [`FuturesOrderHistoryResponse`]
/// and converted, so a body of another shape cannot read as an empty page.
#[derive(Clone, Debug)]
pub struct FuturesOrderEventsResponse {
    pub server_time: Option<String>,
    pub order_events: Vec<FuturesOrderEventWrapper>,
    pub continuation_token: Option<String>,
    /// Rows the projection could not represent. Each reader decides what a row means for it.
    pub skipped_rows: Vec<SkippedHistoryRow>,
    /// The earliest event time on the page in milliseconds, over every element including the
    /// skipped ones. The venue returns history newest first, so with a continuation token this is
    /// how far back the page reaches.
    pub oldest_event_ms: Option<i64>,
}

/// An order history row the projection could not represent, with what could be read of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkippedHistoryRow {
    pub order_id: Option<String>,
    pub tradeable: Option<String>,
    /// When the event happened, in milliseconds. A stamp before the epoch places the row nowhere,
    /// so it reads as newer than any state.
    pub event_ms: i64,
    /// The row is of a kind the documentation does not list, so the order and contract read from
    /// it are a guess at its shape: they can withhold an order but rule nothing out.
    pub undocumented: bool,
}

impl SkippedHistoryRow {
    fn new(identity: HistoryRowIdentity, event_ms: i64, undocumented: bool) -> Self {
        Self {
            order_id: identity.order_id,
            tradeable: identity.tradeable,
            event_ms,
            undocumented,
        }
    }

    fn of_order(order: FuturesOrderHistoryOrder, event_ms: i64) -> Self {
        Self {
            order_id: Some(order.uid),
            tradeable: Some(order.tradeable),
            event_ms,
            undocumented: false,
        }
    }

    /// Whether this row may be a state of `order_id` that the state at `state_ms` does not
    /// supersede. A row that names no order may be any order's, as may an undocumented kind.
    #[must_use]
    pub fn may_supersede(&self, order_id: &str, state_ms: i64) -> bool {
        (self.undocumented || self.order_id.as_deref().is_none_or(|id| id == order_id))
            && self.event_ms >= state_ms
    }
}

// Futures Order History Models

/// Response from the Kraken Futures order history endpoint, `/api/history/v3/orders`.
///
/// Each element carries one lifecycle event keyed by its kind, and the order inside it names the
/// contract as `tradeable` and the side as `direction`, with millisecond timestamps. The venue
/// can answer with a success status and an error body, so `result` and `error` are read before
/// the shape is checked; see [`Self::into_order_events`].
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FuturesOrderHistoryResponse {
    #[serde(default)]
    pub result: Option<KrakenApiResult>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub server_time: Option<String>,
    #[serde(default)]
    pub elements: Option<Vec<FuturesOrderHistoryElement>>,
    #[serde(default)]
    pub continuation_token: Option<String>,
}

/// One order history element: the event and when it happened.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FuturesOrderHistoryElement {
    pub uid: String,
    pub timestamp: i64,
    pub event: FuturesOrderHistoryEvent,
}

/// An order history event, externally tagged by its kind.
///
/// The documented kinds are modeled; one the documentation does not list is kept by name, and one
/// whose payload does not decode is kept with the reason, so the surrounding page still decodes.
#[derive(Clone, Debug)]
pub enum FuturesOrderHistoryEvent {
    OrderPlaced(FuturesOrderHistoryOrderEvent),
    OrderUpdated(FuturesOrderHistoryOrderUpdate),
    OrderCancelled(FuturesOrderHistoryOrderEvent),
    OrderRejected(FuturesOrderHistoryOrderEvent),
    /// An edit the venue refused; the order stands as `old_order`.
    OrderEditRejected(FuturesOrderHistoryEditRejected),
    /// A request naming an order the venue does not hold; it carries no order state.
    OrderNotFound(FuturesOrderHistoryOrderNotFound),
    Unreadable {
        kind: String,
        reason: String,
        identity: HistoryRowIdentity,
    },
    Unknown {
        kind: String,
        identity: HistoryRowIdentity,
    },
}

/// The order and contract a row names, read leniently from a payload that does not decode.
#[derive(Clone, Debug, Default)]
pub struct HistoryRowIdentity {
    pub order_id: Option<String>,
    pub tradeable: Option<String>,
}

impl HistoryRowIdentity {
    /// Reads each field from the first of `positions` holding a usable value. Every other value
    /// stays raw, so one that `serde_json::Value` could not hold, such as `1e999`, cannot cost the
    /// row its identity.
    fn read(payload: &RawValue, positions: &[&str]) -> Self {
        type RawFields = AHashMap<String, Box<RawValue>>;

        let payload: RawFields = serde_json::from_str(payload.get()).unwrap_or_default();
        let orders: Vec<RawFields> = positions
            .iter()
            .filter_map(|position| payload.get(*position))
            .filter_map(|order| serde_json::from_str(order.get()).ok())
            .collect();

        let field = |name: &str, usable: fn(&str) -> bool| {
            orders.iter().find_map(|order| {
                order
                    .get(name)
                    .and_then(|value| serde_json::from_str::<String>(value.get()).ok())
                    .filter(|value| usable(value))
            })
        };

        Self {
            order_id: field("uid", |uid| VenueOrderId::new_checked(uid).is_ok()),
            tradeable: field("tradeable", |tradeable| !tradeable.is_empty()),
        }
    }
}

/// Decodes a documented kind's payload from its raw JSON text, which keeps a numeric quantity's
/// digits. A payload that does not decode is an unreadable row rather than a failed page.
fn read_documented_event<'de, A, T>(
    map: &mut A,
    kind: &str,
    positions: &[&str],
    wrap: fn(T) -> FuturesOrderHistoryEvent,
) -> Result<FuturesOrderHistoryEvent, A::Error>
where
    A: serde::de::MapAccess<'de>,
    T: DeserializeOwned,
{
    let payload: Box<RawValue> = map.next_value()?;

    Ok(match serde_json::from_str(payload.get()) {
        Ok(event) => wrap(event),
        Err(e) => FuturesOrderHistoryEvent::Unreadable {
            kind: kind.to_string(),
            reason: e.to_string(),
            identity: HistoryRowIdentity::read(&payload, positions),
        },
    })
}

impl<'de> Deserialize<'de> for FuturesOrderHistoryEvent {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct EventVisitor;

        impl<'de> serde::de::Visitor<'de> for EventVisitor {
            type Value = FuturesOrderHistoryEvent;

            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str("an order history event keyed by its kind")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                // The kind is the first key naming a documented event, wherever it sits among any
                // other keys; the first key is reported when no key does.
                let mut event = None;
                let mut undocumented: Option<(String, Box<RawValue>)> = None;

                while let Some(key) = map.next_key::<String>()? {
                    if event.is_some() {
                        map.next_value::<serde::de::IgnoredAny>()?;
                        continue;
                    }

                    event = Some(match key.as_str() {
                        "OrderPlaced" => read_documented_event(
                            &mut map,
                            &key,
                            &["order"],
                            FuturesOrderHistoryEvent::OrderPlaced,
                        )?,
                        "OrderUpdated" => read_documented_event(
                            &mut map,
                            &key,
                            &["newOrder", "oldOrder"],
                            FuturesOrderHistoryEvent::OrderUpdated,
                        )?,
                        "OrderCancelled" => read_documented_event(
                            &mut map,
                            &key,
                            &["order"],
                            FuturesOrderHistoryEvent::OrderCancelled,
                        )?,
                        "OrderRejected" => read_documented_event(
                            &mut map,
                            &key,
                            &["order"],
                            FuturesOrderHistoryEvent::OrderRejected,
                        )?,
                        "OrderEditRejected" => read_documented_event(
                            &mut map,
                            &key,
                            &["oldOrder", "attemptedOrder"],
                            FuturesOrderHistoryEvent::OrderEditRejected,
                        )?,
                        "OrderNotFound" => read_documented_event(
                            &mut map,
                            &key,
                            &[],
                            FuturesOrderHistoryEvent::OrderNotFound,
                        )?,
                        _ => {
                            let payload = map.next_value()?;
                            if undocumented.is_none() {
                                undocumented = Some((key, payload));
                            }

                            continue;
                        }
                    });
                }

                Ok(event.unwrap_or_else(|| {
                    let (kind, identity) = undocumented.map_or_else(
                        || (String::new(), HistoryRowIdentity::default()),
                        |(kind, payload)| {
                            let identity = HistoryRowIdentity::read(
                                &payload,
                                &["order", "newOrder", "oldOrder"],
                            );
                            (kind, identity)
                        },
                    );

                    FuturesOrderHistoryEvent::Unknown { kind, identity }
                }))
            }
        }

        deserializer.deserialize_map(EventVisitor)
    }
}

/// An event that carries one order: placed, canceled or rejected.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FuturesOrderHistoryOrderEvent {
    pub order: FuturesOrderHistoryOrder,
}

/// An update event, carrying the order before and after the edit.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FuturesOrderHistoryOrderUpdate {
    pub new_order: FuturesOrderHistoryOrder,
}

/// A refused edit, carrying the order as it stands.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FuturesOrderHistoryEditRejected {
    pub old_order: FuturesOrderHistoryOrder,
}

/// A request for an order the venue does not hold.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FuturesOrderHistoryOrderNotFound {
    #[serde(default)]
    pub order_id: Option<String>,
}

fn deserialize_order_uid<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let uid = String::deserialize(deserializer)?;
    VenueOrderId::new_checked(&uid).map_err(serde::de::Error::custom)?;
    Ok(uid)
}

/// An order as the history endpoint reports it.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FuturesOrderHistoryOrder {
    /// An ID that cannot be a venue order ID does not decode, so its row is skipped.
    #[serde(deserialize_with = "deserialize_order_uid")]
    pub uid: String,
    pub tradeable: String,
    pub direction: KrakenFuturesHistoryDirection,
    #[serde(with = "decimal")]
    pub quantity: Decimal,
    #[serde(with = "decimal")]
    pub filled: Decimal,
    /// Absent for a market order, which the venue reports as zero or as an empty string.
    #[serde(default, deserialize_with = "optional_decimal_or_empty::deserialize")]
    pub limit_price: Option<Decimal>,
    #[serde(default)]
    pub order_type: Option<KrakenFuturesHistoryOrderType>,
    #[serde(default)]
    pub client_id: Option<String>,
    #[serde(default)]
    pub reduce_only: bool,
    pub timestamp: i64,
    pub last_update_timestamp: i64,
}

fn millis_to_rfc3339(millis: i64) -> Option<String> {
    let nanos = u64::try_from(millis).ok()?.checked_mul(1_000_000)?;
    Some(unix_nanos_to_iso8601_millis(UnixNanos::from(nanos)))
}

impl FuturesOrderHistoryResponse {
    /// Projects each element onto the event wrapper the readers consume.
    ///
    /// A venue error reported with a success status fails the read with the venue's reason, and a
    /// body without an `elements` array fails it as a parse error, so neither reads as an empty
    /// page. An update, and a refused edit, are represented by the order as it stands afterwards.
    /// A not-found event carries no order state and is skipped. A kind the documentation does not
    /// list, a documented kind whose payload does not decode, an order whose direction the venue
    /// could not decode, an order whose type is missing or reported as `Unknown`, and an order
    /// with a timestamp before the epoch may carry order state the projection cannot read, so each
    /// is skipped with a warning and listed in `skipped_rows`. `Unknown` is how the venue reports a
    /// source type it could not decode, so it establishes no order type, and in particular not a
    /// market order. The venue fills the required `limitPrice` of a market order with a zero or
    /// an empty string and a missing client id with an empty string, so a market-like order (a
    /// market order or a venue-initiated kind) carries no price and an empty client id is
    /// `None`; a limit order keeps its price even at zero, since futures instruments allow
    /// non-positive prices. The contract name is kept as the venue spells it;
    /// the readers resolve it case-insensitively. The history order carries no trigger price, and
    /// the engine cannot materialize a stop order without one, so a stop row is reported as the
    /// limit or market order it executes as once triggered. The order type is the only place the
    /// history states a time in force or post-only, so it sets both.
    ///
    /// # Errors
    ///
    /// Returns an error if the body carries a venue error or has no `elements` array.
    pub fn into_order_events(self) -> Result<FuturesOrderEventsResponse, KrakenHttpError> {
        if let Some(error) = self.error {
            return Err(KrakenHttpError::ApiError(vec![error]));
        }

        if self.result == Some(KrakenApiResult::Error) {
            return Err(KrakenHttpError::ApiError(vec![
                "order history request failed without a reason".to_string(),
            ]));
        }

        let Some(elements) = self.elements else {
            return Err(KrakenHttpError::ParseError(
                "order history page has no `elements` array".to_string(),
            ));
        };

        let mut skipped_rows = Vec::new();
        let oldest_event_ms = elements.iter().map(|element| element.timestamp).min();

        let order_events = elements
            .into_iter()
            .filter_map(|element| {
                let event_ms = if element.timestamp < 0 {
                    i64::MAX
                } else {
                    element.timestamp
                };

                let (order, event_type) = match element.event {
                    FuturesOrderHistoryEvent::OrderPlaced(event) => {
                        (event.order, KrakenFuturesOrderEventType::Place)
                    }
                    FuturesOrderHistoryEvent::OrderUpdated(event) => {
                        (event.new_order, KrakenFuturesOrderEventType::Edit)
                    }
                    FuturesOrderHistoryEvent::OrderCancelled(event) => {
                        (event.order, KrakenFuturesOrderEventType::Cancel)
                    }
                    FuturesOrderHistoryEvent::OrderRejected(event) => {
                        (event.order, KrakenFuturesOrderEventType::Reject)
                    }
                    FuturesOrderHistoryEvent::OrderEditRejected(event) => {
                        (event.old_order, KrakenFuturesOrderEventType::Edit)
                    }
                    FuturesOrderHistoryEvent::OrderNotFound(event) => {
                        log::warn!(
                            "Skipping order history event {} (order not found {:?}): no order state",
                            element.uid,
                            event.order_id
                        );
                        return None;
                    }
                    FuturesOrderHistoryEvent::Unreadable {
                        kind,
                        reason,
                        identity,
                    } => {
                        log::warn!(
                            "Skipping order history event {} of kind {kind} for order {:?} on {:?}: payload does not decode: {reason}",
                            element.uid,
                            identity.order_id,
                            identity.tradeable,
                        );
                        skipped_rows.push(SkippedHistoryRow::new(identity, event_ms, false));
                        return None;
                    }
                    FuturesOrderHistoryEvent::Unknown { kind, identity } => {
                        log::warn!(
                            "Skipping order history event {} of undocumented kind {kind:?} for order {:?}",
                            element.uid,
                            identity.order_id,
                        );
                        skipped_rows.push(SkippedHistoryRow::new(identity, event_ms, true));
                        return None;
                    }
                };

                let state_ms = match event_type {
                    KrakenFuturesOrderEventType::Cancel | KrakenFuturesOrderEventType::Reject => {
                        element.timestamp
                    }
                    _ => order.last_update_timestamp.min(element.timestamp),
                };

                // The event time is when this state became known; a refused edit, for one,
                // leaves the order's own stamp at its last change.
                let (Some(timestamp), Some(last_update_timestamp)) = (
                    millis_to_rfc3339(order.timestamp),
                    millis_to_rfc3339(order.last_update_timestamp.max(element.timestamp)),
                ) else {
                    log::warn!(
                        "Skipping order history event {} for order {} on {}: timestamp before the epoch",
                        element.uid,
                        order.uid,
                        order.tradeable
                    );
                    skipped_rows.push(SkippedHistoryRow::of_order(order, event_ms));
                    return None;
                };

                let side = match order.direction {
                    KrakenFuturesHistoryDirection::Buy => KrakenOrderSide::Buy,
                    KrakenFuturesHistoryDirection::Sell => KrakenOrderSide::Sell,
                    KrakenFuturesHistoryDirection::Unknown => {
                        log::warn!(
                            "Skipping order history event {} for order {} on {}: direction unknown",
                            element.uid,
                            order.uid,
                            order.tradeable
                        );
                        skipped_rows.push(SkippedHistoryRow::of_order(order, event_ms));
                        return None;
                    }
                };

                // `Unknown` is how the venue reports a source type it could not decode, so
                // neither it nor a missing type establishes what the order is.
                let kind = match order.order_type {
                    Some(KrakenFuturesHistoryOrderType::Unknown) | None => {
                        let situation = if order.order_type.is_none() {
                            "order type missing"
                        } else {
                            "order type reported as Unknown"
                        };

                        log::warn!(
                            "Skipping order history event {} for order {} (client id {:?}) on {}: {situation}",
                            element.uid,
                            order.uid,
                            order.client_id.as_deref().filter(|id| !id.is_empty()),
                            order.tradeable
                        );
                        skipped_rows.push(SkippedHistoryRow::of_order(order, event_ms));
                        return None;
                    }
                    Some(kind) => kind,
                };

                let market_like = matches!(
                    kind,
                    KrakenFuturesHistoryOrderType::Market
                        | KrakenFuturesHistoryOrderType::Liquidation
                        | KrakenFuturesHistoryOrderType::PartialLiquidation
                        | KrakenFuturesHistoryOrderType::CoveredLiquidation
                        | KrakenFuturesHistoryOrderType::Assignment
                        | KrakenFuturesHistoryOrderType::HedgeAssignment
                        | KrakenFuturesHistoryOrderType::Unwind
                        | KrakenFuturesHistoryOrderType::Block
                        | KrakenFuturesHistoryOrderType::Rfq
                );

                let limit_price = match kind {
                    _ if market_like => None,
                    // A stop with the placeholder price has no limit leg.
                    KrakenFuturesHistoryOrderType::Stop => {
                        order.limit_price.filter(|price| !price.is_zero())
                    }
                    _ => order.limit_price,
                };

                let order_type = match (kind, limit_price) {
                    (KrakenFuturesHistoryOrderType::Stop, Some(_)) => KrakenFuturesOrderType::Limit,
                    (KrakenFuturesHistoryOrderType::Stop, None) => KrakenFuturesOrderType::Market,
                    (kind, _) => kind.into(),
                };

                let (time_in_force, post_only) = match kind {
                    KrakenFuturesHistoryOrderType::Ioc
                    | KrakenFuturesHistoryOrderType::HedgeImmediateOrCancel => {
                        (TimeInForce::Ioc, false)
                    }
                    KrakenFuturesHistoryOrderType::FillOrKill => (TimeInForce::Fok, false),
                    KrakenFuturesHistoryOrderType::Post => (TimeInForce::Gtc, true),
                    KrakenFuturesHistoryOrderType::Limit
                    | KrakenFuturesHistoryOrderType::Market
                    | KrakenFuturesHistoryOrderType::Stop
                    | KrakenFuturesHistoryOrderType::Liquidation
                    | KrakenFuturesHistoryOrderType::PartialLiquidation
                    | KrakenFuturesHistoryOrderType::CoveredLiquidation
                    | KrakenFuturesHistoryOrderType::Assignment
                    | KrakenFuturesHistoryOrderType::HedgeAssignment
                    | KrakenFuturesHistoryOrderType::Unwind
                    | KrakenFuturesHistoryOrderType::Block
                    | KrakenFuturesHistoryOrderType::Rfq
                    | KrakenFuturesHistoryOrderType::Unknown => (TimeInForce::Gtc, false),
                };

                Some(FuturesOrderEventWrapper {
                    order: FuturesOrderEvent {
                        order_id: order.uid,
                        cli_ord_id: order.client_id.filter(|id| !id.is_empty()),
                        order_type,
                        symbol: order.tradeable,
                        side,
                        quantity: order.quantity,
                        filled: order.filled,
                        limit_price,
                        stop_price: None,
                        timestamp,
                        last_update_timestamp,
                        reduce_only: order.reduce_only,
                        time_in_force,
                        post_only,
                    },
                    event_type,
                    reduced_quantity: None,
                    event_ms,
                    state_ms,
                })
            })
            .collect();

        Ok(FuturesOrderEventsResponse {
            server_time: self.server_time,
            order_events,
            continuation_token: self.continuation_token,
            skipped_rows,
            oldest_event_ms,
        })
    }
}

// Futures Fills Models

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FuturesFill {
    #[serde(rename = "fill_id")]
    pub fill_id: String,
    pub symbol: String,
    pub side: KrakenOrderSide,
    #[serde(rename = "order_id")]
    pub order_id: String,
    pub fill_time: String,
    #[serde(with = "decimal")]
    pub size: Decimal,
    #[serde(with = "decimal")]
    pub price: Decimal,
    pub fill_type: KrakenFillType,
    /// The client order ID under the key the fills API documents.
    #[serde(rename = "cliOrdId", default)]
    pub cli_ord_id: Option<String>,
    /// The client order ID under the snake-case key the WebSocket feeds use, read as well since the
    /// key the REST response carries is not verified against the live venue.
    #[serde(rename = "cli_ord_id", default)]
    pub cli_ord_id_snake_case: Option<String>,
    #[serde(rename = "fee_paid", default, with = "optional_decimal")]
    pub fee_paid: Option<Decimal>,
    #[serde(rename = "fee_currency", default)]
    pub fee_currency: Option<String>,
}

impl FuturesFill {
    /// The client order ID under whichever key the response carries.
    #[must_use]
    pub fn client_order_id(&self) -> Option<&str> {
        self.cli_ord_id
            .as_deref()
            .or(self.cli_ord_id_snake_case.as_deref())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FuturesFillsResponse {
    pub result: KrakenApiResult,
    #[serde(default)]
    pub server_time: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub fills: Vec<FuturesFill>,
}

// Futures Positions Models

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FuturesPosition {
    pub side: KrakenPositionSide,
    pub symbol: String,
    #[serde(with = "decimal")]
    pub price: Decimal,
    pub fill_time: String,
    #[serde(with = "decimal")]
    pub size: Decimal,
    #[serde(default, with = "optional_decimal")]
    pub unrealized_funding: Option<Decimal>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FuturesOpenPositionsResponse {
    pub result: KrakenApiResult,
    #[serde(default)]
    pub server_time: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub open_positions: Vec<FuturesPosition>,
}

// Futures Order Execution Models

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FuturesSendOrderResponse {
    pub result: KrakenApiResult,
    #[serde(default)]
    pub server_time: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
    pub send_status: Option<FuturesSendStatus>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FuturesSendStatus {
    #[serde(rename = "order_id", default)]
    pub order_id: Option<String>,
    #[serde(rename = "order_tag", default)]
    pub order_tag: Option<String>,
    pub status: String,
    #[serde(default)]
    pub order_events: Option<Vec<FuturesSendOrderEvent>>,
    #[serde(rename = "cli_ord_id", default)]
    pub cli_ord_id: Option<String>,
    #[serde(rename = "receivedTime", default)]
    pub received_time: Option<String>,
}

impl FuturesSendStatus {
    /// Whether the order events report an execution of the order.
    pub(crate) fn has_execution(&self) -> bool {
        self.order_events
            .iter()
            .flatten()
            .any(|event| event.event_type == KrakenFuturesOrderEventType::Execution)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FuturesSendOrderEvent {
    #[serde(rename = "type")]
    pub event_type: KrakenFuturesOrderEventType,
    #[serde(default)]
    pub order: Option<FuturesOrderEventData>,
    #[serde(default)]
    pub order_trigger: Option<FuturesOrderTriggerData>,
    #[serde(default, with = "optional_decimal")]
    pub reduced_quantity: Option<Decimal>,
    // Execution event fields
    #[serde(rename = "executionId", default)]
    pub execution_id: Option<String>,
    #[serde(default, with = "optional_decimal")]
    pub price: Option<Decimal>,
    #[serde(default, with = "optional_decimal")]
    pub amount: Option<Decimal>,
    #[serde(rename = "orderPriorEdit", default)]
    pub order_prior_edit: Option<Box<FuturesOrderEventData>>,
    #[serde(rename = "orderPriorExecution", default)]
    pub order_prior_execution: Option<Box<FuturesOrderEventData>>,
    #[serde(rename = "takerReducedQuantity", default, with = "optional_decimal")]
    pub taker_reduced_quantity: Option<Decimal>,
    // Reject event fields
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub uid: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FuturesOrderEventData {
    #[serde(rename = "orderId")]
    pub order_id: String,
    #[serde(rename = "cliOrdId", default)]
    pub cli_ord_id: Option<String>,
    #[serde(rename = "type")]
    pub order_type: KrakenFuturesOrderType,
    pub symbol: String,
    pub side: KrakenOrderSide,
    #[serde(with = "decimal")]
    pub quantity: Decimal,
    #[serde(with = "decimal")]
    pub filled: Decimal,
    #[serde(rename = "limitPrice", default, with = "optional_decimal")]
    pub limit_price: Option<Decimal>,
    #[serde(rename = "stopPrice", default, with = "optional_decimal")]
    pub stop_price: Option<Decimal>,
    pub timestamp: String,
    #[serde(rename = "lastUpdateTimestamp")]
    pub last_update_timestamp: String,
    #[serde(rename = "reduceOnly", default)]
    pub reduce_only: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FuturesOrderTriggerData {
    pub uid: String,
    #[serde(rename = "clientId", default)]
    pub client_id: Option<String>,
    #[serde(rename = "type")]
    pub order_type: KrakenFuturesOrderType,
    pub symbol: String,
    pub side: KrakenOrderSide,
    #[serde(with = "decimal")]
    pub quantity: Decimal,
    #[serde(rename = "limitPrice", default, with = "optional_decimal")]
    pub limit_price: Option<Decimal>,
    #[serde(rename = "limitPriceOffsetValue", default, with = "optional_decimal")]
    pub limit_price_offset_value: Option<Decimal>,
    #[serde(rename = "limitPriceOffsetUnit", default)]
    pub limit_price_offset_unit: Option<String>,
    #[serde(rename = "triggerPrice")]
    #[serde(with = "decimal")]
    pub trigger_price: Decimal,
    #[serde(rename = "triggerSide")]
    pub trigger_side: KrakenTriggerSide,
    #[serde(rename = "triggerSignal")]
    pub trigger_signal: KrakenTriggerSignal,
    #[serde(rename = "reduceOnly", default)]
    pub reduce_only: bool,
    pub timestamp: String,
    #[serde(rename = "lastUpdateTimestamp")]
    pub last_update_timestamp: String,
}

/// The error body Kraken documents for every order endpoint in place of the success body.
///
/// Unknown fields are denied, so a body that reports on any order beside the error does not match.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct FuturesErrorResponse {
    result: KrakenApiResult,
    error: String,
    #[serde(default)]
    errors: Vec<String>,
    #[serde(default)]
    server_time: Option<String>,
}

impl FuturesErrorResponse {
    /// The codes of an error `body`, or `None` when `body` is anything else.
    pub(crate) fn parse_codes(body: &str) -> Option<Vec<String>> {
        let response: Self = serde_json::from_str(body).ok()?;
        if response.result != KrakenApiResult::Error || response.error.is_empty() {
            return None;
        }

        let mut codes = response.errors;
        if !codes.contains(&response.error) {
            codes.insert(0, response.error);
        }

        Some(codes)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FuturesCancelOrderResponse {
    pub result: KrakenApiResult,
    #[serde(default)]
    pub server_time: Option<String>,
    pub cancel_status: FuturesCancelStatus,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FuturesCancelStatus {
    pub status: KrakenSendStatus,
    #[serde(rename = "order_id", default)]
    pub order_id: Option<String>,
    #[serde(rename = "cli_ord_id", default)]
    pub cli_ord_id: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FuturesEditOrderResponse {
    pub result: KrakenApiResult,
    #[serde(default)]
    pub server_time: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
    pub edit_status: Option<FuturesEditStatus>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FuturesEditStatus {
    pub status: String,
    /// The order ID under the key the edit API documents.
    #[serde(rename = "orderId", default)]
    pub order_id: Option<String>,
    /// The order ID under the snake-case key the send response uses, read as well since the key
    /// the edit response carries is not verified against the live venue.
    #[serde(rename = "order_id", default)]
    pub order_id_snake_case: Option<String>,
    #[serde(rename = "cli_ord_id", default)]
    pub cli_ord_id: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FuturesBatchOrderResponse {
    pub result: KrakenApiResult,
    #[serde(default)]
    pub server_time: Option<String>,
    pub batch_status: Vec<FuturesSendStatus>,
}

/// Response for batch cancel operations via `/derivatives/api/v3/batchorder`.
///
/// When sending only cancel operations, the response has a different format
/// with individual cancel status items.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FuturesBatchCancelResponse {
    pub result: KrakenApiResult,
    #[serde(default)]
    pub server_time: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub batch_status: Vec<FuturesBatchCancelStatus>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FuturesBatchCancelStatus {
    #[serde(default)]
    pub order_id: Option<String>,
    #[serde(default)]
    pub cli_ord_id: Option<String>,
    #[serde(default)]
    pub status: Option<KrakenSendStatus>,
    #[serde(default)]
    pub cancel_status: Option<FuturesCancelStatus>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FuturesCancelAllOrdersResponse {
    pub result: KrakenApiResult,
    #[serde(default)]
    pub server_time: Option<String>,
    pub cancel_status: FuturesCancelAllStatus,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FuturesCancelAllStatus {
    pub status: KrakenSendStatus,
    #[serde(default)]
    pub cancelled_orders: Vec<CancelledOrder>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CancelledOrder {
    #[serde(rename = "order_id", default)]
    pub order_id: Option<String>,
    #[serde(default)]
    pub cli_ord_id: Option<String>,
}

// Futures Public Executions Models

/// Response from the Kraken Futures trade history endpoint, `/derivatives/api/v3/history`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FuturesTradeHistoryResponse {
    pub history: Vec<FuturesHistoryTrade>,
}

/// The RFC 3339 timestamp and identifiers of a trade in Kraken Futures history.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FuturesHistoryTrade {
    pub time: String,
    /// Matches the `uid` of the trade's public execution.
    #[serde(default)]
    pub uid: Option<String>,
    /// Matches the `trade_id` of the trade on the Unified WebSocket.
    #[serde(default)]
    pub sequence_id: Option<String>,
}

/// Response from the Kraken Futures public executions endpoint.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FuturesPublicExecutionsResponse {
    pub elements: Vec<FuturesPublicExecutionElement>,
    #[serde(default)]
    pub len: Option<i64>,
    #[serde(default)]
    pub continuation_token: Option<String>,
}

/// A single execution element from the public executions response.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FuturesPublicExecutionElement {
    pub uid: String,
    pub timestamp: i64,
    pub event: FuturesPublicExecutionEvent,
}

/// The event wrapper containing the execution details.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FuturesPublicExecutionEvent {
    #[serde(rename = "Execution")]
    pub execution: FuturesPublicExecutionWrapper,
}

/// Wrapper containing the actual execution data.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FuturesPublicExecutionWrapper {
    pub execution: FuturesPublicExecution,
    #[serde(default)]
    pub taker_reduced_quantity: Option<String>,
}

/// The actual execution/trade data.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FuturesPublicExecution {
    pub uid: String,
    pub maker_order: FuturesPublicOrder,
    pub taker_order: FuturesPublicOrder,
    pub timestamp: i64,
    pub quantity: String,
    pub price: String,
    #[serde(default)]
    pub mark_price: Option<String>,
    #[serde(default)]
    pub limit_filled: Option<bool>,
    #[serde(default)]
    pub usd_value: Option<String>,
}

/// Order information within an execution.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FuturesPublicOrder {
    pub uid: String,
    pub tradeable: String,
    pub direction: String,
    pub quantity: String,
    pub timestamp: i64,
    #[serde(default)]
    pub limit_price: Option<String>,
    #[serde(default)]
    pub order_type: Option<String>,
    #[serde(default)]
    pub reduce_only: Option<bool>,
    #[serde(default)]
    pub last_update_timestamp: Option<i64>,
}

// Futures Accounts Models

/// Response from the Kraken Futures accounts endpoint.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FuturesAccountsResponse {
    pub result: KrakenApiResult,
    #[serde(default)]
    pub accounts: AHashMap<String, FuturesAccount>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub server_time: Option<String>,
}

/// Kraken Futures account type.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum KrakenFuturesAccountType {
    /// Multi-collateral margin account (flex).
    MultiCollateralMarginAccount,
    /// Single-collateral margin account.
    MarginAccount,
    /// Cash account (no margin).
    CashAccount,
    /// Unknown account type.
    #[serde(other)]
    Unknown,
}

/// A Kraken Futures account (margin or multi-collateral).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FuturesAccount {
    #[serde(rename = "type")]
    pub account_type: KrakenFuturesAccountType,
    /// Currency of a single-collateral margin account; its `auxiliary` and `marginRequirements`
    /// figures are in this currency. Absent on cash and flex accounts.
    #[serde(default)]
    pub currency: Option<String>,
    /// Balances for margin accounts (symbol -> amount).
    #[serde(default, with = "decimal_map")]
    pub balances: AHashMap<String, Decimal>,
    /// Currencies for flex/multi-collateral accounts.
    #[serde(default)]
    pub currencies: AHashMap<String, FuturesFlexCurrency>,
    /// Auxiliary info for margin accounts.
    #[serde(default)]
    pub auxiliary: Option<FuturesAuxiliary>,
    /// Margin requirements.
    #[serde(default)]
    pub margin_requirements: Option<FuturesMarginRequirements>,
    /// Portfolio value (for flex accounts).
    #[serde(default, with = "optional_decimal")]
    pub portfolio_value: Option<Decimal>,
    /// Available margin (for flex accounts).
    #[serde(default, with = "optional_decimal")]
    pub available_margin: Option<Decimal>,
    /// Initial margin (for flex accounts).
    #[serde(default, with = "optional_decimal")]
    pub initial_margin: Option<Decimal>,
    /// Total maintenance margin held for open positions (for flex accounts, in USD).
    #[serde(default, with = "optional_decimal")]
    pub maintenance_margin: Option<Decimal>,
    /// PnL (for flex accounts).
    #[serde(default, with = "optional_decimal")]
    pub pnl: Option<Decimal>,
}

/// Currency info for flex/multi-collateral accounts.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FuturesFlexCurrency {
    #[serde(with = "decimal")]
    pub quantity: Decimal,
    #[serde(default, with = "optional_decimal")]
    pub value: Option<Decimal>,
    #[serde(default, with = "optional_decimal")]
    pub collateral: Option<Decimal>,
    #[serde(default, with = "optional_decimal")]
    pub available: Option<Decimal>,
}

/// Auxiliary account info for margin accounts.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FuturesAuxiliary {
    #[serde(default, with = "optional_decimal")]
    pub usd: Option<Decimal>,
    /// Portfolio value.
    #[serde(default, with = "optional_decimal")]
    pub pv: Option<Decimal>,
    /// Profit/loss.
    #[serde(default, with = "optional_decimal")]
    pub pnl: Option<Decimal>,
    /// Available funds.
    #[serde(default, with = "optional_decimal")]
    pub af: Option<Decimal>,
    #[serde(default, with = "optional_decimal")]
    pub funding: Option<Decimal>,
}

/// Margin requirements for an account.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FuturesMarginRequirements {
    /// Initial margin.
    #[serde(default, with = "optional_decimal")]
    pub im: Option<Decimal>,
    /// Maintenance margin.
    #[serde(default, with = "optional_decimal")]
    pub mm: Option<Decimal>,
    /// Liquidation threshold.
    #[serde(default, with = "optional_decimal")]
    pub lt: Option<Decimal>,
    /// Termination threshold.
    #[serde(default, with = "optional_decimal")]
    pub tt: Option<Decimal>,
}

#[cfg(test)]
mod tests {
    use rstest::rstest;
    use rust_decimal_macros::dec;

    use super::*;

    fn load_test_data(filename: &str) -> String {
        let path = format!("test_data/{filename}");
        std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("Failed to load test data from {path}: {e}"))
    }

    // Kraken documents index rows with no field but `symbol` guaranteed, and one of those must not
    // cost the prices of every contract.
    #[rstest]
    fn test_parse_futures_tickers_accepts_a_row_without_tag_and_pair() {
        let mut data: serde_json::Value =
            serde_json::from_str(&load_test_data("http_futures_tickers_unified.json")).unwrap();
        let row = data["tickers"][0].as_object_mut().unwrap();
        row.remove("tag");
        row.remove("pair");

        let response: FuturesTickersResponse = serde_json::from_value(data).unwrap();

        assert_eq!(response.tickers.len(), 3);
        assert_eq!(response.tickers[0].index_price, Some(dec!(48126.38)));
    }

    #[rstest]
    fn test_parse_futures_edit_order_response_reads_the_documented_order_id() {
        let data = load_test_data("http_edit_order_futures.json");

        let response: FuturesEditOrderResponse = serde_json::from_str(&data).unwrap();

        assert_eq!(response.result, KrakenApiResult::Success);
        assert_eq!(
            response.server_time.as_deref(),
            Some("2019-09-05T16:47:47.521Z")
        );
        let edit_status = response.edit_status.unwrap();
        assert_eq!(edit_status.status, "edited");
        assert_eq!(
            edit_status.order_id.as_deref(),
            Some("022774bc-2c4a-4f26-9317-436c8d85746d")
        );
        assert_eq!(edit_status.order_id_snake_case, None);
    }

    #[rstest]
    fn test_parse_futures_cancel_all_orders_with_no_orders_to_cancel_status() {
        // Regression for the venue response shape that broke parsing in production:
        // the `cancelStatus.status` field is `noOrdersToCancel` even when one or more
        // orders were canceled in the same call. The `cancelledOrders` array carries
        // the actual canceled order ids, so the parser must accept this status.
        let raw = r#"{
            "result": "success",
            "cancelStatus": {
                "receivedTime": "2026-04-10T13:17:23.291Z",
                "cancelOnly": "PF_XBTUSD",
                "status": "noOrdersToCancel",
                "cancelledOrders": [
                    {
                        "order_id": "a182b1c0-cd01-4d1c-853b-605e936f412b",
                        "cliOrdId": "5f173994-f660-4809-b97a-586221fe5926"
                    }
                ],
                "orderEvents": []
            },
            "serverTime": "2026-04-10T13:17:23.291Z"
        }"#;

        let response: FuturesCancelAllOrdersResponse =
            serde_json::from_str(raw).expect("Failed to parse cancel-all response");

        assert_eq!(response.result, KrakenApiResult::Success);
        assert_eq!(
            response.cancel_status.status,
            KrakenSendStatus::NoOrdersToCancel
        );
        assert_eq!(response.cancel_status.cancelled_orders.len(), 1);
        assert_eq!(
            response.cancel_status.cancelled_orders[0]
                .order_id
                .as_deref(),
            Some("a182b1c0-cd01-4d1c-853b-605e936f412b")
        );
        assert_eq!(
            response.cancel_status.cancelled_orders[0]
                .cli_ord_id
                .as_deref(),
            Some("5f173994-f660-4809-b97a-586221fe5926")
        );
    }

    #[rstest]
    fn test_parse_futures_open_orders() {
        let data = load_test_data("http_futures_open_orders.json");
        let response: FuturesOpenOrdersResponse =
            serde_json::from_str(&data).expect("Failed to parse futures open orders");

        assert_eq!(response.result, KrakenApiResult::Success);
        assert_eq!(response.open_orders.len(), 3);

        let order = &response.open_orders[0];
        assert_eq!(order.order_id, "2ce038ae-c144-4de7-a0f1-82f7f4fca864");
        assert_eq!(order.symbol, "PI_ETHUSD");
        assert_eq!(order.side, KrakenOrderSide::Buy);
        assert_eq!(order.order_type, KrakenFuturesOrderType::Limit);
        assert_eq!(order.limit_price, Some(dec!(1200)));
        assert_eq!(order.unfilled_size, Some(dec!(100)));
        assert_eq!(order.filled_size, dec!(0));

        let trigger_order = &response.open_orders[1];
        assert_eq!(
            trigger_order.order_id,
            "c8135f52-2a86-4e26-b629-43cc37da9dbf"
        );
        assert_eq!(trigger_order.order_type, KrakenFuturesOrderType::TakeProfit);
        assert_eq!(trigger_order.symbol, "PI_XBTUSD");
        assert_eq!(trigger_order.side, KrakenOrderSide::Buy);
        assert_eq!(trigger_order.limit_price, None);
        assert_eq!(trigger_order.stop_price, Some(dec!(1880.4)));
        assert_eq!(trigger_order.unfilled_size, None);
        assert_eq!(trigger_order.received_time, "2023-04-07T15:14:25.995Z");
        assert_eq!(trigger_order.status, KrakenFuturesOrderStatus::Untouched);
        assert_eq!(trigger_order.filled_size, dec!(0));
        assert_eq!(trigger_order.reduce_only, Some(true));
        assert_eq!(trigger_order.last_update_time, "2023-04-07T15:14:25.995Z");
        assert_eq!(
            trigger_order.trigger_signal,
            Some(KrakenTriggerSignal::Last)
        );
        assert_eq!(trigger_order.cli_ord_id, None);
    }

    #[rstest]
    fn test_parse_futures_orders_status() {
        let data = load_test_data("http_futures_orders_status.json");
        let response: FuturesOrdersStatusResponse =
            serde_json::from_str(&data).expect("Failed to parse futures orders status");

        assert_eq!(response.result, KrakenApiResult::Success);
        assert_eq!(response.orders.len(), 2);

        let part_filled = &response.orders[0];
        assert_eq!(
            part_filled.order.order_id,
            "5f6d15a5-8c9e-4b0a-9d3f-5a2b7c8d9e0f"
        );
        assert_eq!(
            part_filled.order.cli_ord_id.as_deref(),
            Some("uuid-mp-held-001")
        );
        assert_eq!(part_filled.order.side, KrakenOrderSide::Buy);
        assert_eq!(part_filled.order.quantity, Some(dec!(0.001)));
        assert_eq!(part_filled.order.filled, Some(dec!(0.0004)));
        assert_eq!(part_filled.order.limit_price, Some(dec!(70000)));
        assert!(!part_filled.order.reduce_only);
        assert_eq!(
            part_filled.status,
            KrakenFuturesOrderLifecycleStatus::Cancelled
        );
        assert_eq!(part_filled.update_reason.as_deref(), Some("PARTIAL_FILL"));

        let open = &response.orders[1];
        assert_eq!(open.order.quantity, Some(dec!(0.0002)));
        assert_eq!(open.order.filled, Some(dec!(0)));
        assert!(open.order.reduce_only);
        assert_eq!(open.status, KrakenFuturesOrderLifecycleStatus::EnteredBook);
        assert_eq!(open.update_reason, None);
    }

    #[rstest]
    fn test_parse_futures_instruments_maker_protection() {
        let data = load_test_data("http_futures_instruments_maker_protection.json");
        let response: FuturesInstrumentsResponse =
            serde_json::from_str(&data).expect("Failed to parse futures instruments");

        assert_eq!(response.result, KrakenApiResult::Success);
        assert_eq!(response.instruments.len(), 2);

        let protected = &response.instruments[0];
        assert_eq!(protected.symbol, "PF_ATOMUSD");
        assert_eq!(protected.maker_protection_millis, Some(20));

        // The venue omits makerProtectionMillis entirely on unprotected
        // markets; absent must decode the same as no protection configured.
        let unprotected = &response.instruments[1];
        assert_eq!(unprotected.symbol, "PF_ETHUSD");
        assert_eq!(unprotected.maker_protection_millis, None);
    }

    /// The open-orders and fills APIs document the client order ID as `cliOrdId`. The snake-case
    /// key is read as well, and a body carrying both reads the documented one rather than failing.
    #[rstest]
    #[case::documented_key(r#","cliOrdId":"doc-1""#, Some("doc-1"))]
    #[case::snake_case_key(r#","cli_ord_id":"snake-1""#, Some("snake-1"))]
    #[case::both_keys(r#","cliOrdId":"doc-1","cli_ord_id":"snake-1""#, Some("doc-1"))]
    #[case::neither_key("", None)]
    fn test_futures_open_order_and_fill_read_either_client_order_id_key(
        #[case] keys: &str,
        #[case] expected: Option<&str>,
    ) {
        let order: FuturesOpenOrder = serde_json::from_str(&format!(
            r#"{{"order_id":"o1","symbol":"PI_XBTUSD","side":"buy","orderType":"lmt","limitPrice":1.0,"unfilledSize":1.0,"receivedTime":"2023-04-07T14:15:30.250Z","status":"untouched","filledSize":0.0,"reduceOnly":false,"lastUpdateTime":"2023-04-07T14:15:30.250Z"{keys}}}"#
        ))
        .unwrap();
        let fill: FuturesFill = serde_json::from_str(&format!(
            r#"{{"fill_id":"f1","symbol":"PI_XBTUSD","side":"buy","order_id":"o1","fillTime":"2023-04-07T15:20:45.500Z","size":1,"price":1.0,"fillType":"taker"{keys}}}"#
        ))
        .unwrap();

        assert_eq!(order.client_order_id(), expected);
        assert_eq!(fill.client_order_id(), expected);
    }

    #[rstest]
    fn test_parse_futures_fills() {
        let data = load_test_data("http_futures_fills.json");
        let response: FuturesFillsResponse =
            serde_json::from_str(&data).expect("Failed to parse futures fills");

        assert_eq!(response.result, KrakenApiResult::Success);
        assert_eq!(response.fills.len(), 3);

        let fill = &response.fills[0];
        assert_eq!(fill.fill_id, "cad76f07-814e-4dc6-8478-7867407b6bff");
        assert_eq!(fill.symbol, "PI_XBTUSD");
        assert_eq!(fill.side, KrakenOrderSide::Buy);
        assert_eq!(fill.size, dec!(5000));
        assert_eq!(fill.price, dec!(27937.5));
        assert_eq!(fill.fill_type, KrakenFillType::Maker);
        assert_eq!(fill.fee_currency, Some("BTC".to_string()));
        assert_eq!(response.fills[1].fill_type, KrakenFillType::Taker);
        assert_eq!(response.fills[2].fill_type, KrakenFillType::Assignee);
    }

    #[rstest]
    fn test_parse_futures_open_positions() {
        let data = load_test_data("http_futures_open_positions.json");
        let response: FuturesOpenPositionsResponse =
            serde_json::from_str(&data).expect("Failed to parse futures open positions");

        assert_eq!(response.result, KrakenApiResult::Success);
        assert_eq!(response.open_positions.len(), 2);

        let position = &response.open_positions[0];
        assert_eq!(position.side, KrakenPositionSide::Short);
        assert_eq!(position.symbol, "PI_XBTUSD");
        assert_eq!(position.size, dec!(8000));
        assert!(position.unrealized_funding.is_some());
    }

    #[rstest]
    fn test_parse_futures_orderbook() {
        let data = load_test_data("http_futures_orderbook.json");
        let response: FuturesOrderBookResponse =
            serde_json::from_str(&data).expect("Failed to parse futures orderbook");

        assert_eq!(response.result, KrakenApiResult::Success);
        assert_eq!(response.order_book.bids.len(), 3);
        assert_eq!(response.order_book.asks.len(), 3);

        let best_bid = &response.order_book.bids[0];
        assert_eq!(best_bid.price, dec!(105900));
        assert_eq!(best_bid.qty, dec!(0.5));

        let best_ask = &response.order_book.asks[0];
        assert_eq!(best_ask.price, dec!(105950));
        assert_eq!(best_ask.qty, dec!(0.3));
    }

    #[rstest]
    fn test_parse_futures_historical_funding_rates() {
        let data = load_test_data("http_futures_historical_funding_rates.json");
        let response: FuturesHistoricalFundingRatesResponse =
            serde_json::from_str(&data).expect("Failed to parse historical funding rates");

        assert_eq!(response.result, KrakenApiResult::Success);
        assert_eq!(response.rates.len(), 3);

        let rate = &response.rates[0];
        assert_eq!(rate.timestamp, "2025-07-10T16:00:00.000Z");
        assert_eq!(rate.relative_funding_rate, dec!(0.00015));
        assert_eq!(rate.funding_rate, dec!(0.000075));

        let negative_rate = &response.rates[1];
        assert_eq!(negative_rate.relative_funding_rate, dec!(-0.00005));
    }

    #[rstest]
    fn test_parse_futures_orderbook_preserves_decimal_precision() {
        let data = load_test_data("http_futures_orderbook_precision.json");
        let level: FuturesOrderBookLevel = serde_json::from_str(&data).unwrap();

        assert_eq!(level.price, dec!(0.1234567890123456789012345678));
        assert_eq!(level.qty, dec!(123456789.123456789));
    }

    fn order_history_events(fixture: &str) -> FuturesOrderEventsResponse {
        let data = load_test_data(fixture);
        order_history_events_from(&data)
    }

    fn order_history_events_from(data: &str) -> FuturesOrderEventsResponse {
        let response: FuturesOrderHistoryResponse =
            serde_json::from_str(data).expect("Failed to parse futures order history");
        response
            .into_order_events()
            .expect("the page carries elements")
    }

    fn placed_element(order: &str) -> String {
        format!(
            r#"{{"elements":[{{"uid":"e1","timestamp":1680876930250,"event":{{"OrderPlaced":{{"order":{order}}}}}}}]}}"#
        )
    }

    /// Each documented event kind maps onto the event type the readers switch on.
    #[rstest]
    fn test_parse_futures_order_events_uses_enum_event_type() {
        let response = order_history_events("http_futures_order_events.json");

        assert_eq!(response.order_events.len(), 3);
        assert_eq!(
            response.order_events[0].event_type,
            KrakenFuturesOrderEventType::Place
        );
        assert_eq!(
            response.order_events[1].event_type,
            KrakenFuturesOrderEventType::Edit
        );
        assert_eq!(
            response.order_events[2].event_type,
            KrakenFuturesOrderEventType::Cancel
        );
        assert_eq!(response.continuation_token.as_deref(), Some("simb178"));
    }

    /// An update carries the order after the edit.
    #[rstest]
    fn test_parse_futures_order_events_update_uses_the_new_order() {
        let response = order_history_events("http_futures_order_events.json");
        let updated = &response.order_events[1].order;

        assert_eq!(updated.filled, dec!(10000));
        assert_eq!(updated.order_type, KrakenFuturesOrderType::Market);
        assert_eq!(updated.limit_price, None, "a zero limit price is no price");
        assert_eq!(updated.cli_ord_id, None, "an empty client id is no id");
    }

    /// The contract name is kept as the venue spells it, and the millisecond timestamps are
    /// formatted for the readers, which parse RFC 3339.
    #[rstest]
    fn test_parse_futures_order_events_keeps_the_tradeable_and_formats_timestamps() {
        let response = order_history_events("http_futures_order_events.json");
        let canceled = &response.order_events[2].order;

        assert_eq!(canceled.symbol, "pi_xbtusd");
        assert_eq!(canceled.timestamp, "2023-04-07T13:00:00.000Z");
        assert_eq!(canceled.last_update_timestamp, "2023-04-07T16:00:00.000Z");
        assert!(canceled.reduce_only);
        assert_eq!(canceled.limit_price, Some(dec!(26000.0)));
        assert_eq!(
            canceled.stop_price, None,
            "the history schema has no trigger price"
        );
    }

    /// A stop row carries no trigger price, which the engine needs to materialize a stop order,
    /// so it is reported as the limit or market order it executes as once triggered.
    #[rstest]
    #[case::with_limit("26000.0", KrakenFuturesOrderType::Limit, Some(dec!(26000.0)))]
    #[case::without_limit("0", KrakenFuturesOrderType::Market, None)]
    fn test_parse_futures_order_events_reports_a_stop_as_its_triggered_order(
        #[case] limit_price: &str,
        #[case] expected_type: KrakenFuturesOrderType,
        #[case] expected_price: Option<Decimal>,
    ) {
        let data = placed_element(&format!(
            r#"{{"uid":"o1","tradeable":"PI_XBTUSD","direction":"Sell","quantity":"2000","filled":"0","limitPrice":"{limit_price}","orderType":"Stop","clientId":"","reduceOnly":true,"timestamp":1680876930250,"lastUpdateTimestamp":1680876930250}}"#
        ));
        let response = order_history_events_from(&data);
        let order = &response.order_events[0].order;

        assert_eq!(order.order_type, expected_type);
        assert_eq!(order.limit_price, expected_price);
        assert_eq!(order.stop_price, None);
    }

    /// A market order's placeholder price, empty or zero, is no price; a limit order keeps its
    /// price even at zero, since futures instruments allow non-positive prices.
    #[rstest]
    #[case::market_empty("Market", "", None)]
    #[case::market_zero("Market", "0", None)]
    #[case::limit_zero("Limit", "0", Some(dec!(0)))]
    fn test_parse_futures_order_events_reads_the_limit_price_by_order_kind(
        #[case] order_type: &str,
        #[case] limit_price: &str,
        #[case] expected: Option<Decimal>,
    ) {
        let data = placed_element(&format!(
            r#"{{"uid":"o1","tradeable":"PI_XBTUSD","direction":"Buy","quantity":"1","filled":"1","limitPrice":"{limit_price}","orderType":"{order_type}","clientId":"","reduceOnly":false,"timestamp":1680876930250,"lastUpdateTimestamp":1680876930250}}"#
        ));
        let response = order_history_events_from(&data);

        assert_eq!(response.order_events[0].order.limit_price, expected);
    }

    /// A rejected order reports as rejected.
    #[rstest]
    fn test_parse_futures_order_events_maps_a_rejection() {
        let data = r#"{"elements":[{"uid":"e1","timestamp":1680876930250,"event":{"OrderRejected":{"order":{"uid":"o1","tradeable":"PI_XBTUSD","direction":"Buy","quantity":"1","filled":"0","limitPrice":"70000","orderType":"Limit","clientId":"","reduceOnly":false,"timestamp":1680876930250,"lastUpdateTimestamp":1680876930250},"reason":"insufficient_margin"}}}]}"#;
        let response = order_history_events_from(data);

        assert_eq!(
            response.order_events[0].event_type,
            KrakenFuturesOrderEventType::Reject
        );
    }

    /// An order whose type the venue reports as `Unknown` establishes no order type, so its row
    /// is skipped and counted, while the sibling rows of the page are kept with their fields
    /// intact. A not-found event carries no state and is skipped without counting; an
    /// undocumented kind may carry state and counts.
    #[rstest]
    fn test_parse_futures_order_events_skips_an_unknown_order_type_and_keeps_siblings() {
        let response = order_history_events("http_futures_order_events_unknown.json");

        assert_eq!(response.order_events.len(), 1);
        let sibling = &response.order_events[0];
        assert_eq!(sibling.event_type, KrakenFuturesOrderEventType::Edit);
        assert_eq!(sibling.reduced_quantity, None);
        assert_eq!(sibling.order.order_id, "abc");
        assert_eq!(sibling.order.cli_ord_id, None);
        assert_eq!(sibling.order.order_type, KrakenFuturesOrderType::Limit);
        assert_eq!(sibling.order.symbol, "PF_XBTUSD");
        assert_eq!(sibling.order.side, KrakenOrderSide::Buy);
        assert_eq!(sibling.order.quantity, dec!(1.0));
        assert_eq!(sibling.order.filled, dec!(0.5));
        assert_eq!(sibling.order.limit_price, Some(dec!(70000.0)));
        assert_eq!(sibling.order.stop_price, None);
        assert_eq!(sibling.order.timestamp, "2026-05-18T00:00:00.000Z");
        assert_eq!(
            sibling.order.last_update_timestamp,
            "2026-05-18T00:00:01.000Z"
        );
        assert!(!sibling.order.reduce_only);
        assert_eq!(
            response.server_time.as_deref(),
            Some("2026-05-18T00:00:03.000Z")
        );
        assert_eq!(response.continuation_token, None);
        assert_eq!(
            response.skipped_rows.len(),
            2,
            "the Unknown type and the undocumented kind count; the not-found event does not"
        );
    }

    /// A page reaches back to its oldest event whatever the projection keeps, so the oldest time
    /// counts a not-found or undocumented element as well as a kept one.
    #[rstest]
    #[case::not_found(r#"{"OrderNotFound":{"orderId":"gone"}}"#)]
    #[case::undocumented(r#"{"OrderSomethingNew":{"order":{"uid":"x"}}}"#)]
    fn test_parse_futures_order_events_oldest_time_counts_every_element(#[case] oldest: &str) {
        let kept = r#"{"OrderPlaced":{"order":{"uid":"o1","tradeable":"PF_XBTUSD","direction":"Buy","quantity":"1","filled":"0","limitPrice":"70000","orderType":"Limit","clientId":"","reduceOnly":false,"timestamp":1680876930250,"lastUpdateTimestamp":1680876930250},"reason":"new_user_order"}}"#;
        let data = format!(
            r#"{{"elements":[{{"uid":"e2","timestamp":1680876931000,"event":{kept}}},{{"uid":"e1","timestamp":1680876930000,"event":{oldest}}}]}}"#
        );

        let response = order_history_events_from(&data);

        assert_eq!(response.order_events.len(), 1);
        assert_eq!(response.oldest_event_ms, Some(1_680_876_930_000));
    }

    /// A row skipped for a timestamp before the epoch names the order it carries, so a lookup
    /// cannot rule that order out.
    #[rstest]
    fn test_parse_futures_order_events_names_the_order_of_a_pre_epoch_row() {
        let data = r#"{"elements":[{"uid":"e1","timestamp":1680876930250,"event":{"OrderPlaced":{"order":{"uid":"o-pre","tradeable":"PF_XBTUSD","direction":"Buy","quantity":"1","filled":"0","limitPrice":"70000","orderType":"Limit","clientId":"","reduceOnly":false,"timestamp":-1,"lastUpdateTimestamp":-1},"reason":"new_user_order"}}}]}"#;

        let response = order_history_events_from(data);

        assert!(response.order_events.is_empty());
        assert_eq!(
            response.skipped_rows,
            vec![SkippedHistoryRow {
                order_id: Some("o-pre".to_string()),
                tradeable: Some("PF_XBTUSD".to_string()),
                event_ms: 1_680_876_930_250,
                undocumented: false,
            }]
        );
    }

    /// A page reaches back to its oldest event whatever the projection keeps, so a skipped row
    /// counts toward the oldest time. A skipped row names its order when it carries one, and an
    /// undocumented kind is marked, since its shape is only a guess.
    #[rstest]
    fn test_parse_futures_order_events_reports_what_the_page_covers() {
        let response = order_history_events("http_futures_order_events_unknown.json");

        assert_eq!(
            response.oldest_event_ms,
            Some(1_779_062_400_000),
            "the oldest element is the skipped Unknown-type row"
        );
        let rows: Vec<_> = response
            .skipped_rows
            .iter()
            .map(|row| (row.order_id.as_deref(), row.undocumented))
            .collect();
        assert_eq!(rows, vec![(Some("abc"), false), (Some("abc"), true)]);
    }

    /// `Unknown` is how the venue reports a source type it could not decode, so neither it nor a
    /// missing type establishes what the order is: the row is skipped with its price rather than
    /// reported as a market order, the sibling row is kept, and the row is listed as skipped.
    #[rstest]
    #[case::missing_type("")]
    #[case::undocumented_type(r#""orderType":"SomethingNew","#)]
    fn test_parse_futures_order_events_skips_an_unmappable_order_type(#[case] order_type: &str) {
        let data = format!(
            r#"{{"elements":[{{"uid":"e1","timestamp":1680876930250,"event":{{"OrderPlaced":{{"order":{{"uid":"o1","tradeable":"PF_XBTUSD","direction":"Sell","quantity":"3","filled":"1",{order_type}"limitPrice":"70000","clientId":"cl-1","reduceOnly":true,"timestamp":1680876930250,"lastUpdateTimestamp":1680876930250}}}}}}}},{{"uid":"e2","timestamp":1680877245500,"event":{{"OrderPlaced":{{"order":{{"uid":"o2","tradeable":"PF_XBTUSD","direction":"Buy","quantity":"2","filled":"0.5","limitPrice":"69500.5","orderType":"Limit","clientId":"cl-2","reduceOnly":false,"timestamp":1680877245500,"lastUpdateTimestamp":1680877245500}}}}}}}}]}}"#
        );
        let response = order_history_events_from(&data);

        assert_eq!(response.order_events.len(), 1);
        let sibling = &response.order_events[0];
        assert_eq!(sibling.event_type, KrakenFuturesOrderEventType::Place);
        assert_eq!(sibling.order.order_id, "o2");
        assert_eq!(sibling.order.cli_ord_id.as_deref(), Some("cl-2"));
        assert_eq!(sibling.order.order_type, KrakenFuturesOrderType::Limit);
        assert_eq!(sibling.order.symbol, "PF_XBTUSD");
        assert_eq!(sibling.order.side, KrakenOrderSide::Buy);
        assert_eq!(sibling.order.quantity, dec!(2));
        assert_eq!(sibling.order.filled, dec!(0.5));
        assert_eq!(sibling.order.limit_price, Some(dec!(69500.5)));
        assert_eq!(sibling.order.stop_price, None);
        assert_eq!(sibling.order.timestamp, "2023-04-07T14:20:45.500Z");
        assert_eq!(
            sibling.order.last_update_timestamp,
            "2023-04-07T14:20:45.500Z"
        );
        assert!(!sibling.order.reduce_only);
        assert_eq!(
            response.skipped_rows.len(),
            1,
            "the row is listed as skipped"
        );
    }

    /// A timestamp before the epoch cannot be reported, so the row is skipped rather than dated
    /// at the epoch.
    #[rstest]
    fn test_parse_futures_order_events_skips_a_negative_timestamp() {
        let data = r#"{"elements":[{"uid":"e1","timestamp":-1,"event":{"OrderPlaced":{"order":{"uid":"o1","tradeable":"PF_XBTUSD","direction":"Buy","quantity":"1","filled":"0","limitPrice":"70000","orderType":"Limit","clientId":"","reduceOnly":false,"timestamp":-1,"lastUpdateTimestamp":-1}}}}]}"#;
        let response: FuturesOrderHistoryResponse = serde_json::from_str(data).unwrap();
        let response = response.into_order_events().unwrap();

        assert!(response.order_events.is_empty());
        assert_eq!(
            response.skipped_rows.len(),
            1,
            "the row is listed as skipped"
        );
    }

    /// The kind is found wherever it sits among the event's keys.
    #[rstest]
    fn test_parse_futures_order_events_finds_the_kind_after_other_keys() {
        let data = r#"{"elements":[{"uid":"e1","timestamp":1680877245500,"event":{"version":1,"OrderCancelled":{"order":{"uid":"o1","tradeable":"PI_XBTUSD","direction":"Buy","quantity":"1","filled":"0","limitPrice":"70000","orderType":"Limit","clientId":"","reduceOnly":false,"timestamp":1680876930250,"lastUpdateTimestamp":1680876930250}}}}]}"#;
        let response = order_history_events_from(data);

        assert_eq!(
            response.order_events[0].event_type,
            KrakenFuturesOrderEventType::Cancel
        );
    }

    /// A report is dated at the event when that is later than the order's own update stamp, as
    /// for a refused edit.
    #[rstest]
    fn test_parse_futures_order_events_dates_a_report_at_the_event() {
        let data = r#"{"elements":[{"uid":"e1","timestamp":1680877245500,"event":{"OrderEditRejected":{"oldOrder":{"uid":"o1","tradeable":"PI_XBTUSD","direction":"Buy","quantity":"1","filled":"0","limitPrice":"70000","orderType":"Limit","clientId":"","reduceOnly":false,"timestamp":1680876930250,"lastUpdateTimestamp":1680876930250}}}}]}"#;
        let response = order_history_events_from(data);

        assert_eq!(
            response.order_events[0].order.last_update_timestamp,
            "2023-04-07T14:20:45.500Z"
        );
    }

    /// An empty event object is an undocumented kind, not a failed page.
    #[rstest]
    fn test_parse_futures_order_events_tolerates_an_empty_event() {
        let data = r#"{"elements":[{"uid":"e1","timestamp":1,"event":{}}]}"#;
        let response: FuturesOrderHistoryResponse = serde_json::from_str(data).unwrap();

        assert!(matches!(
            response.elements.as_deref(),
            Some([FuturesOrderHistoryElement { event: FuturesOrderHistoryEvent::Unknown { kind, .. }, .. }]) if kind.is_empty()
        ));
    }

    /// A documented kind whose payload does not decode is a skipped row naming what can be read of
    /// it, each field from the first documented position holding a usable value, and the page's
    /// other rows are kept.
    #[rstest]
    #[case::bad_quantity(
        r#"{"OrderCancelled":{"order":{"uid":"o-bad","tradeable":"PF_XBTUSD","quantity":"oops"}}}"#,
        Some("o-bad"),
        Some("PF_XBTUSD")
    )]
    #[case::number_out_of_range(
        r#"{"OrderCancelled":{"order":{"uid":"o-bad","tradeable":"PF_XBTUSD","quantity":1e999}}}"#,
        Some("o-bad"),
        Some("PF_XBTUSD")
    )]
    #[case::missing_uid(
        r#"{"OrderCancelled":{"order":{"tradeable":"PF_XBTUSD"}}}"#,
        None,
        Some("PF_XBTUSD")
    )]
    #[case::mistyped_uid(
        r#"{"OrderCancelled":{"order":{"uid":5,"tradeable":"PF_XBTUSD"}}}"#,
        None,
        Some("PF_XBTUSD")
    )]
    #[case::invalid_uid(
        r#"{"OrderCancelled":{"order":{"uid":"","tradeable":"PF_XBTUSD"}}}"#,
        None,
        Some("PF_XBTUSD")
    )]
    #[case::missing_tradeable(
        r#"{"OrderCancelled":{"order":{"uid":"o-bad"}}}"#,
        Some("o-bad"),
        None
    )]
    #[case::payload_not_an_object(r#"{"OrderCancelled":"gone"}"#, None, None)]
    #[case::no_order_position(r#"{"OrderCancelled":{}}"#, None, None)]
    #[case::mistyped_not_found(r#"{"OrderNotFound":{"orderId":5}}"#, None, None)]
    #[case::update_read_from_the_old_order(
        r#"{"OrderUpdated":{"newOrder":{"uid":"","tradeable":""},"oldOrder":{"uid":"o-bad","tradeable":"PF_XBTUSD"}}}"#,
        Some("o-bad"),
        Some("PF_XBTUSD")
    )]
    #[case::refused_edit_read_from_the_attempted_order(
        r#"{"OrderEditRejected":{"oldOrder":{"uid":7},"attemptedOrder":{"uid":"o-bad","tradeable":"PF_XBTUSD"}}}"#,
        Some("o-bad"),
        Some("PF_XBTUSD")
    )]
    fn test_parse_futures_order_events_skips_an_unreadable_row_and_keeps_siblings(
        #[case] unreadable: &str,
        #[case] expected_order: Option<&str>,
        #[case] expected_contract: Option<&str>,
    ) {
        let sibling = r#"{"OrderPlaced":{"order":{"uid":"o-sibling","tradeable":"PF_XBTUSD","direction":"Buy","quantity":"1","filled":"0","limitPrice":"70000","orderType":"Limit","clientId":"","reduceOnly":false,"timestamp":1680876930250,"lastUpdateTimestamp":1680876930250}}}"#;
        let data = format!(
            r#"{{"elements":[{{"uid":"e2","timestamp":1680876931000,"event":{unreadable}}},{{"uid":"e1","timestamp":1680876930000,"event":{sibling}}}]}}"#
        );

        let response = order_history_events_from(&data);

        assert_eq!(response.order_events.len(), 1);
        assert_eq!(response.order_events[0].order.order_id, "o-sibling");
        assert_eq!(
            response.skipped_rows,
            vec![SkippedHistoryRow {
                order_id: expected_order.map(str::to_string),
                tradeable: expected_contract.map(str::to_string),
                event_ms: 1_680_876_931_000,
                undocumented: false,
            }]
        );
    }

    /// A row whose order ID cannot be an ID does not decode, so it names no order unless another
    /// documented position of the row does.
    #[rstest]
    #[case::empty_on_a_limit_row("", "Limit")]
    #[case::empty_on_an_unknown_type("", "Unknown")]
    #[case::whitespace(" ", "Limit")]
    #[case::non_ascii("\u{e9}", "Limit")]
    fn test_parse_futures_order_events_reads_an_invalid_order_id_as_naming_no_order(
        #[case] uid: &str,
        #[case] order_type: &str,
    ) {
        let data = format!(
            r#"{{"elements":[{{"uid":"e1","timestamp":1680876930250,"event":{{"OrderPlaced":{{"order":{{"uid":"{uid}","tradeable":"PF_XBTUSD","direction":"Buy","quantity":"1","filled":"0","limitPrice":"70000","orderType":"{order_type}","clientId":"","reduceOnly":false,"timestamp":1680876930250,"lastUpdateTimestamp":1680876930250}}}}}}}}]}}"#
        );

        let response = order_history_events_from(&data);

        assert!(response.order_events.is_empty());
        assert_eq!(
            response.skipped_rows,
            vec![SkippedHistoryRow {
                order_id: None,
                tradeable: Some("PF_XBTUSD".to_string()),
                event_ms: 1_680_876_930_250,
                undocumented: false,
            }]
        );
    }

    /// An update's invalid new order leaves its old order to name the row, whatever else decodes.
    #[rstest]
    fn test_parse_futures_order_events_reads_an_update_from_its_old_order_past_an_invalid_id() {
        let order = |uid: &str| {
            format!(
                r#"{{"uid":"{uid}","tradeable":"PF_XBTUSD","direction":"Buy","quantity":"1","filled":"0","limitPrice":"70000","orderType":"Limit","clientId":"","reduceOnly":false,"timestamp":1680876930250,"lastUpdateTimestamp":1680876930250}}"#
            )
        };

        let data = format!(
            r#"{{"elements":[{{"uid":"e1","timestamp":1680876930250,"event":{{"OrderUpdated":{{"oldOrder":{},"newOrder":{}}}}}}}]}}"#,
            order("o-old"),
            order(""),
        );

        let response = order_history_events_from(&data);

        assert_eq!(
            response.skipped_rows,
            vec![SkippedHistoryRow {
                order_id: Some("o-old".to_string()),
                tradeable: Some("PF_XBTUSD".to_string()),
                event_ms: 1_680_876_930_250,
                undocumented: false,
            }]
        );
    }

    /// A row keeps the first documented kind it names, so a malformed later key does not cost it.
    #[rstest]
    fn test_parse_futures_order_events_keeps_the_first_documented_kind() {
        let data = r#"{"elements":[{"uid":"e1","timestamp":1680876930250,"event":{"OrderPlaced":{"order":{"uid":"o1","tradeable":"PF_XBTUSD","direction":"Buy","quantity":"1","filled":"0","limitPrice":"70000","orderType":"Limit","clientId":"","reduceOnly":false,"timestamp":1680876930250,"lastUpdateTimestamp":1680876930250}},"OrderCancelled":"not an event"}}]}"#;

        let response = order_history_events_from(data);

        assert!(response.skipped_rows.is_empty());
        assert_eq!(
            response.order_events[0].event_type,
            KrakenFuturesOrderEventType::Place
        );
    }

    /// A row's envelope is the page's structure, which the documentation requires of every
    /// element, so an element without one fails the read rather than reading as a skipped row.
    #[rstest]
    #[case::not_an_object("1")]
    #[case::no_event(r#"{"uid":"e1","timestamp":1}"#)]
    #[case::event_not_an_object(r#"{"uid":"e1","timestamp":1,"event":"OrderPlaced"}"#)]
    #[case::no_uid(r#"{"timestamp":1,"event":{}}"#)]
    #[case::no_timestamp(r#"{"uid":"e1","event":{}}"#)]
    #[case::mistyped_timestamp(r#"{"uid":"e1","timestamp":"now","event":{}}"#)]
    fn test_parse_futures_order_events_fail_on_an_invalid_element(#[case] element: &str) {
        let data = format!(r#"{{"elements":[{element}]}}"#);

        assert!(serde_json::from_str::<FuturesOrderHistoryResponse>(&data).is_err());
    }

    /// A numeric quantity keeps all its digits through the row's raw JSON text.
    #[rstest]
    fn test_parse_futures_order_events_keeps_a_numeric_quantity_exact() {
        let data = r#"{"elements":[{"uid":"e1","timestamp":1680876930250,"event":{"OrderPlaced":{"order":{"uid":"o1","tradeable":"PF_XBTUSD","direction":"Buy","quantity":1.2345678901234567891,"filled":0,"limitPrice":"70000","orderType":"Limit","clientId":"","reduceOnly":false,"timestamp":1680876930250,"lastUpdateTimestamp":1680876930250}}}}]}"#;

        let response = order_history_events_from(data);

        assert_eq!(
            response.order_events[0].order.quantity,
            rust_decimal_macros::dec!(1.2345678901234567891)
        );
    }

    /// The order type is the only place the history states a time in force or post-only.
    #[rstest]
    #[case::limit("Limit", TimeInForce::Gtc, false)]
    #[case::ioc("IoC", TimeInForce::Ioc, false)]
    #[case::hedge_ioc("HedgeImmediateOrCancel", TimeInForce::Ioc, false)]
    #[case::fill_or_kill("FillOrKill", TimeInForce::Fok, false)]
    #[case::post("Post", TimeInForce::Gtc, true)]
    #[case::market("Market", TimeInForce::Gtc, false)]
    #[case::stop("Stop", TimeInForce::Gtc, false)]
    fn test_parse_futures_order_events_read_the_time_in_force_from_the_type(
        #[case] order_type: &str,
        #[case] expected_time_in_force: TimeInForce,
        #[case] expected_post_only: bool,
    ) {
        let data = format!(
            r#"{{"elements":[{{"uid":"e1","timestamp":1680876930250,"event":{{"OrderPlaced":{{"order":{{"uid":"o1","tradeable":"PF_XBTUSD","direction":"Buy","quantity":"1","filled":"0","limitPrice":"70000","orderType":"{order_type}","clientId":"","reduceOnly":false,"timestamp":1680876930250,"lastUpdateTimestamp":1680876930250}}}}}}}}]}}"#
        );

        let response = order_history_events_from(&data);

        let event = &response.order_events[0].order;
        assert_eq!(event.time_in_force, expected_time_in_force);
        assert_eq!(event.post_only, expected_post_only);
    }

    /// An order whose direction the venue could not decode has no side to report, so it is skipped.
    #[rstest]
    fn test_parse_futures_order_events_skips_an_unknown_direction() {
        let data = r#"{"elements":[{"uid":"e1","timestamp":1680876930250,"event":{"OrderPlaced":{"order":{"uid":"o1","tradeable":"PF_XBTUSD","direction":"Unknown","quantity":"1","filled":"0","limitPrice":"70000","orderType":"Limit","clientId":"","reduceOnly":false,"timestamp":1680876930250,"lastUpdateTimestamp":1680876930250},"reason":"","reducedQuantity":""}}}]}"#;
        let response: FuturesOrderHistoryResponse = serde_json::from_str(data).unwrap();
        let response = response.into_order_events().unwrap();

        assert!(response.order_events.is_empty());
        assert_eq!(
            response.skipped_rows.len(),
            1,
            "the row is listed as skipped"
        );
    }

    /// A venue error reported with a success status fails the read with the venue's reason, not
    /// as an empty page.
    #[rstest]
    fn test_parse_futures_order_events_fails_on_a_venue_error_body() {
        let data = r#"{"result":"error","error":"apiLimitExceeded"}"#;
        let response: FuturesOrderHistoryResponse = serde_json::from_str(data).unwrap();

        let error = response
            .into_order_events()
            .expect_err("a venue error must fail the read");

        assert!(
            matches!(&error, KrakenHttpError::ApiError(reasons) if reasons == &["apiLimitExceeded"]),
            "unexpected error: {error}"
        );
    }

    /// A body without an `elements` array is not an order history page.
    #[rstest]
    fn test_parse_futures_order_events_requires_elements() {
        let data = r#"{"serverTime":"2023-04-07T16:30:45.678Z"}"#;
        let response: FuturesOrderHistoryResponse = serde_json::from_str(data).unwrap();

        assert!(matches!(
            response.into_order_events(),
            Err(KrakenHttpError::ParseError(_))
        ));
    }

    #[rstest]
    fn test_parse_futures_order_trigger_data_tolerates_unknown_enum_values() {
        // Trigger payload uses non-optional enums, so an `"unknown"` on
        // triggerSide / triggerSignal must not fail the sendStatus batch.
        let data = load_test_data("http_send_order_futures_unknown_trigger.json");
        let response: FuturesSendOrderResponse =
            serde_json::from_str(&data).expect("Failed to parse send-order response with unknown");

        let send_status = response.send_status.expect("sendStatus missing");
        let order_events = send_status.order_events.expect("orderEvents missing");
        let trigger = order_events[0]
            .order_trigger
            .as_ref()
            .expect("orderTrigger missing");

        assert_eq!(trigger.order_type, KrakenFuturesOrderType::Unknown);
        assert_eq!(trigger.trigger_side, KrakenTriggerSide::Unknown);
        assert_eq!(trigger.trigger_signal, KrakenTriggerSignal::Unknown);
    }

    #[rstest]
    fn test_parse_futures_send_order_execution_event_uses_enum_event_type() {
        let data = r#"
        {
          "result": "success",
          "sendStatus": {
            "status": "placed",
            "orderEvents": [
              {
                "type": "EXECUTION",
                "executionId": "c8a35168-8d52-4609-944f-3f32bb0d5c77",
                "price": 35000.5,
                "amount": 1.25,
                "orderPriorExecution": {
                  "orderId": "c8a35168-8d52-4609-944f-3f32bb0d5c77",
                  "cliOrdId": "test-order-001",
                  "type": "lmt",
                  "symbol": "PI_XBTUSD",
                  "side": "buy",
                  "quantity": 2.0,
                  "filled": 0.0,
                  "limitPrice": 35000.5,
                  "timestamp": "2024-01-15T10:30:45.123Z",
                  "lastUpdateTimestamp": "2024-01-15T10:30:45.123Z",
                  "reduceOnly": false
                }
              }
            ]
          }
        }
        "#;
        let response: FuturesSendOrderResponse =
            serde_json::from_str(data).expect("Failed to parse futures send order response");

        let send_status = response.send_status.expect("sendStatus missing");
        let order_events = send_status.order_events.expect("orderEvents missing");

        assert_eq!(order_events.len(), 1);
        assert_eq!(
            order_events[0].event_type,
            KrakenFuturesOrderEventType::Execution
        );
    }
}
