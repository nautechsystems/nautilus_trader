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

//! Prediction-market WebSocket wire messages with exact decimal decoding.

use std::borrow::Cow;

use jiff::Timestamp;
use nautilus_core::serialization::decimal;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize, de::Error as SerdeError};
use ustr::Ustr;

use crate::http::models::TradeSide;

/// Supported FinFeed prediction-market WebSocket stream types.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WsDataType {
    /// Best bid and ask quotes.
    Quote,
    /// Executed trades.
    Trade,
}

/// Outbound WebSocket `hello` command replacing the active subscription for one venue.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct WsHelloRequest {
    /// Constant FinFeed command type (`"hello"`).
    #[serde(rename = "type")]
    pub message_type: &'static str,
    /// Enables periodic server heartbeats during quiet periods.
    pub heartbeat: bool,
    /// Non-empty stream types to subscribe.
    pub subscribe_data_type: Vec<WsDataType>,
    /// Single venue exchange ID served by the endpoint.
    pub subscribe_filter_exchange_id: Vec<Ustr>,
    /// Exact outcome IDs to receive on this venue connection.
    pub subscribe_filter_market_id: Vec<Ustr>,
}

impl WsHelloRequest {
    /// Creates a `hello` command with heartbeats enabled for one venue and market filter.
    #[must_use]
    pub fn new(exchange_id: Ustr, data_types: Vec<WsDataType>, market_ids: Vec<Ustr>) -> Self {
        Self {
            message_type: "hello",
            heartbeat: true,
            subscribe_data_type: data_types,
            subscribe_filter_exchange_id: vec![exchange_id],
            subscribe_filter_market_id: market_ids,
        }
    }
}

/// Inbound WebSocket `hello` subscription acknowledgment.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct WsHelloAck {
    /// Whether the server enabled quiet-period heartbeats.
    #[serde(default)]
    pub heartbeat: Option<bool>,
    /// Active stream types accepted by the server.
    #[serde(default)]
    pub subscribe_data_type: Vec<WsDataType>,
    /// Active exchange filter echoed by the server.
    #[serde(default)]
    pub subscribe_filter_exchange_id: Vec<Ustr>,
    /// Active market filter echoed by the server.
    #[serde(default)]
    pub subscribe_filter_market_id: Vec<Ustr>,
}

/// Inbound WebSocket top-of-book quote frame.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct WsQuote {
    /// Uppercase exchange ID served by this endpoint.
    pub exchange_id: Ustr,
    /// Exact outcome ID for this quote.
    pub market_id: Ustr,
    /// Best bid price, decoded exactly; may be zero when bid size is zero.
    #[serde(deserialize_with = "decimal::deserialize_json")]
    pub bid: Decimal,
    /// Best ask price, decoded exactly; may be zero when ask size is zero.
    #[serde(deserialize_with = "decimal::deserialize_json")]
    pub ask: Decimal,
    /// Size available at the best bid, decoded exactly.
    #[serde(deserialize_with = "decimal::deserialize_json")]
    pub bid_size: Decimal,
    /// Size available at the best ask, decoded exactly.
    #[serde(deserialize_with = "decimal::deserialize_json")]
    pub ask_size: Decimal,
    /// Exchange timestamp, used as native `ts_event`.
    pub timestamp: Timestamp,
    /// Optional FinFeed receipt timestamp retained on the wire model.
    pub time_received: Option<Timestamp>,
}

/// Inbound WebSocket trade execution frame.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct WsTrade {
    /// Uppercase exchange ID served by this endpoint.
    pub exchange_id: Ustr,
    /// Exact outcome ID for this trade.
    pub market_id: Ustr,
    /// Provider trade identifier.
    pub id: String,
    /// Executed price, decoded exactly.
    #[serde(deserialize_with = "decimal::deserialize_json")]
    pub price: Decimal,
    /// Executed size, decoded exactly.
    #[serde(deserialize_with = "decimal::deserialize_json")]
    pub quantity: Decimal,
    /// Optional provider trade-side label; omitted or `null` decodes as `None`, unrecognized labels decode as `Some(TradeSide::Other)`.
    #[serde(default)]
    pub side: Option<TradeSide>,
    /// Optional outcome label; when present, must match the instrument's outcome or the trade is dropped.
    #[serde(default)]
    pub outcome: Option<String>,
    /// Exchange timestamp, used as native `ts_event`.
    pub timestamp: Timestamp,
    /// Optional FinFeed receipt timestamp retained on the wire model.
    pub time_finfeed: Option<Timestamp>,
}

/// Inbound WebSocket planned-shutdown reconnect notice.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct WsReconnect {
    /// Seconds in which the client should reconnect.
    #[serde(default)]
    pub within_seconds: Option<u64>,
    /// Planned UTC cutoff timestamp for the current connection.
    #[serde(default)]
    pub before_time: Option<Timestamp>,
}

/// Inbound WebSocket error frame sent before the server closes the socket.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct WsError {
    /// Provider diagnostic message.
    #[serde(default)]
    pub message: Option<String>,
    /// Machine-readable FinFeed error code.
    #[serde(default)]
    pub error_code: Option<String>,
}

impl WsError {
    /// Returns a fixed diagnostic classification without echoing arbitrary peer text.
    #[must_use]
    pub fn classification(&self) -> &'static str {
        match self.error_code.as_deref() {
            None => "Unspecified",
            Some("ApiKeyNotAllowed") => "ApiKeyNotAllowed",
            Some("EmptyCommand") => "EmptyCommand",
            Some("InvalidFilter") => "InvalidFilter",
            Some("InvalidMessageType") => "InvalidMessageType",
            Some("InvalidSubscribeDataType") => "InvalidSubscribeDataType",
            Some("NullMessage") => "NullMessage",
            Some("ParseError") => "ParseError",
            Some("SubscribeDataTypeRequired") => "SubscribeDataTypeRequired",
            Some("QueueOverflow") => "QueueOverflow",
            Some("InternalError") => "InternalError",
            Some(_) => "Other",
        }
    }

    /// Returns whether this error code reflects invalid client input that will repeat if retried unchanged.
    #[must_use]
    pub fn is_permanent(&self) -> bool {
        matches!(
            self.classification(),
            "ApiKeyNotAllowed"
                | "EmptyCommand"
                | "InvalidFilter"
                | "InvalidMessageType"
                | "InvalidSubscribeDataType"
                | "NullMessage"
                | "ParseError"
                | "SubscribeDataTypeRequired"
        )
    }
}

/// Inbound FinFeed prediction-market WebSocket frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WsServerMessage {
    /// Subscription acknowledgment.
    Hello(WsHelloAck),
    /// Best bid and ask update.
    Quote(WsQuote),
    /// Executed trade update.
    Trade(WsTrade),
    /// Quiet-period liveness frame.
    Heartbeat,
    /// Planned server shutdown notice.
    Reconnect(WsReconnect),
    /// Protocol or runtime error sent before closing the socket.
    Error(WsError),
}

#[derive(Deserialize)]
struct WsEnvelope<'a> {
    #[serde(rename = "type")]
    message_type: Cow<'a, str>,
}

impl WsServerMessage {
    /// Decodes a FinFeed WebSocket JSON payload directly from bytes, preserving exact decimal tokens.
    ///
    /// # Errors
    ///
    /// Returns an error if the frame is not valid JSON, omits or uses an unknown `type`,
    /// or fails exact field decoding.
    pub fn from_slice(bytes: &[u8]) -> Result<Self, serde_json::Error> {
        let envelope: WsEnvelope<'_> = serde_json::from_slice(bytes)?;
        match envelope.message_type.as_ref() {
            "hello" => serde_json::from_slice(bytes).map(Self::Hello),
            "quote" => serde_json::from_slice(bytes).map(Self::Quote),
            "trade" => serde_json::from_slice(bytes).map(Self::Trade),
            "heartbeat" => Ok(Self::Heartbeat),
            "reconnect" => serde_json::from_slice(bytes).map(Self::Reconnect),
            "error" => serde_json::from_slice(bytes).map(Self::Error),
            _ => Err(serde_json::Error::custom(
                "unknown FinFeed WebSocket message type",
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;
    use rust_decimal::Decimal;

    use super::*;

    #[rstest]
    fn hello_request_serializes_without_credentials() {
        let request = WsHelloRequest::new(
            Ustr::from("KALSHI"),
            vec![WsDataType::Quote, WsDataType::Trade],
            vec![Ustr::from("WILL-IT-RAIN_YES")],
        );

        let value = serde_json::to_value(&request).unwrap();
        let expected: serde_json::Value =
            serde_json::from_str(include_str!("../../test_data/ws-hello.json")).unwrap();
        assert_eq!(value, expected);
        assert!(value.get("apikey").is_none());
    }

    #[rstest]
    fn documented_server_frames_decode_exact_values() {
        let hello =
            WsServerMessage::from_slice(include_bytes!("../../test_data/ws-hello.json")).unwrap();
        assert_eq!(
            hello,
            WsServerMessage::Hello(WsHelloAck {
                heartbeat: Some(true),
                subscribe_data_type: vec![WsDataType::Quote, WsDataType::Trade],
                subscribe_filter_exchange_id: vec![Ustr::from("KALSHI")],
                subscribe_filter_market_id: vec![Ustr::from("WILL-IT-RAIN_YES")],
            })
        );

        let quote =
            WsServerMessage::from_slice(include_bytes!("../../test_data/ws-quote.json")).unwrap();
        assert_eq!(
            quote,
            WsServerMessage::Quote(WsQuote {
                exchange_id: Ustr::from("KALSHI"),
                market_id: Ustr::from("WILL-IT-RAIN_YES"),
                bid: Decimal::from_str_exact("0.64").unwrap(),
                ask: Decimal::from_str_exact("0.66").unwrap(),
                bid_size: Decimal::from_str_exact("300").unwrap(),
                ask_size: Decimal::from_str_exact("500").unwrap(),
                timestamp: "2026-06-23T12:34:56.7890000Z".parse().unwrap(),
                time_received: Some("2026-06-23T12:34:56.8010000Z".parse().unwrap()),
            })
        );

        let trade =
            WsServerMessage::from_slice(include_bytes!("../../test_data/ws-trade.json")).unwrap();
        assert_eq!(
            trade,
            WsServerMessage::Trade(WsTrade {
                exchange_id: Ustr::from("KALSHI"),
                market_id: Ustr::from("WILL-IT-RAIN_YES"),
                id: "f3c2a1b0-1234-4d5e-9abc-0123456789ab".to_owned(),
                price: Decimal::from_str_exact("0.65").unwrap(),
                quantity: Decimal::from_str_exact("100").unwrap(),
                side: Some(TradeSide::Buy),
                outcome: None,
                timestamp: "2026-06-23T12:34:56.7890000Z".parse().unwrap(),
                time_finfeed: Some("2026-06-23T12:34:56.8010000Z".parse().unwrap()),
            })
        );

        let heartbeat =
            WsServerMessage::from_slice(include_bytes!("../../test_data/ws-heartbeat.json"))
                .unwrap();
        assert_eq!(heartbeat, WsServerMessage::Heartbeat);

        let reconnect =
            WsServerMessage::from_slice(include_bytes!("../../test_data/ws-reconnect.json"))
                .unwrap();
        assert_eq!(
            reconnect,
            WsServerMessage::Reconnect(WsReconnect {
                within_seconds: Some(10),
                before_time: Some("2026-06-23T12:30:10.0000000Z".parse().unwrap()),
            })
        );

        let error =
            WsServerMessage::from_slice(include_bytes!("../../test_data/ws-error.json")).unwrap();

        let WsServerMessage::Error(error) = error else {
            panic!("expected error frame");
        };

        assert_eq!(
            error.error_code.as_deref(),
            Some("SubscribeDataTypeRequired")
        );
        assert!(error.is_permanent());
    }

    #[rstest]
    #[case(Some("ApiKeyNotAllowed"), "ApiKeyNotAllowed", true)]
    #[case(Some("InvalidFilter"), "InvalidFilter", true)]
    #[case(Some("QueueOverflow"), "QueueOverflow", false)]
    #[case(Some("UnexpectedSecretEcho"), "Other", false)]
    #[case(None, "Unspecified", false)]
    fn error_classification_and_permanence_map_known_codes(
        #[case] code: Option<&str>,
        #[case] expected_class: &str,
        #[case] permanent: bool,
    ) {
        let error = WsError {
            message: Some("peer detail".to_owned()),
            error_code: code.map(ToOwned::to_owned),
        };

        assert_eq!(error.classification(), expected_class);
        assert_eq!(error.is_permanent(), permanent);
    }
}
