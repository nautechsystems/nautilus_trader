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

use std::borrow::Cow;

use ahash::AHashMap;
use derive_builder::Builder;
#[cfg(test)]
use nautilus_core::string::secret::REDACTED;
use nautilus_core::{
    serialization::{
        decimal, deserialize_decimal, deserialize_decimal_from_str,
        deserialize_optional_decimal_from_str, serialize_decimal_as_str,
    },
    string::secret::SecretString,
};
use nautilus_live::book::snapshot::SnapshotGate;
use nautilus_model::{
    data::{
        Bar, Data, FundingRateUpdate, IndexPriceUpdate, MarkPriceUpdate, OrderBookDeltas,
        OrderBookDepth, QuoteTick, TradeTick,
    },
    identifiers::InstrumentId,
    reports::{FillReport, OrderStatusReport},
};
use rust_decimal::Decimal;
use serde::{
    Deserialize, Deserializer, Serialize,
    de::{Error, MapAccess, Visitor, value::MapAccessDeserializer},
};
use serde_json::value::RawValue;
use ustr::Ustr;

use crate::{
    common::{
        enums::{
            HyperliquidBarInterval, HyperliquidFillDirection, HyperliquidLiquidationMethod,
            HyperliquidOrderStatus as HyperliquidOrderStatusEnum, HyperliquidSide,
            HyperliquidTimeInForce, HyperliquidTpSl, HyperliquidTwapStatus,
        },
        parse::is_false_or_none,
    },
    http::models::{
        ClearinghouseState, HyperliquidExchangeAction, HyperliquidExchangeRequest, LeverageInfo,
        SpotClearinghouseState,
    },
};

/// Represents an outbound WebSocket message from client to Hyperliquid.
#[derive(Clone, Debug, Serialize)]
#[serde(tag = "method")]
#[serde(rename_all = "lowercase")]
pub enum HyperliquidWsRequest {
    /// Subscribe to a data feed.
    Subscribe {
        /// Subscription details.
        subscription: SubscriptionRequest,
    },
    /// Unsubscribe from a data feed.
    Unsubscribe {
        /// Subscription details to remove.
        subscription: SubscriptionRequest,
    },
    /// Post a request (info or action).
    Post {
        /// Request ID for tracking.
        id: u64,
        /// Request payload.
        request: PostRequest,
    },
    /// Ping for keepalive.
    Ping,
}

/// Represents subscription request types for WebSocket feeds.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
#[serde(rename_all = "camelCase")]
pub enum SubscriptionRequest {
    /// All mid prices across markets.
    AllMids {
        #[serde(skip_serializing_if = "Option::is_none")]
        dex: Option<String>,
    },
    /// Aggregate asset contexts across all perp dexes.
    AllDexsAssetCtxs,
    /// Notifications for a user.
    Notification { user: String },
    /// Web data for frontend.
    WebData2 { user: String },
    /// Candlestick data.
    Candle {
        coin: Ustr,
        interval: HyperliquidBarInterval,
    },
    /// Level 2 order book.
    L2Book {
        coin: Ustr,
        #[serde(skip_serializing_if = "Option::is_none")]
        #[serde(rename = "nSigFigs")]
        n_sig_figs: Option<u32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        mantissa: Option<u32>,
    },
    /// Compact book feed used by the web application.
    #[serde(rename = "l2")]
    L2 {
        #[serde(rename = "c")]
        coin: Ustr,
        #[serde(rename = "s", skip_serializing_if = "Option::is_none")]
        n_sig_figs: Option<u32>,
        #[serde(rename = "m", skip_serializing_if = "Option::is_none")]
        mantissa: Option<u32>,
    },
    /// Trade updates.
    Trades { coin: Ustr },
    /// Order updates for a user.
    OrderUpdates { user: String },
    /// User events (fills, funding, liquidations).
    UserEvents { user: String },
    /// User fill history.
    UserFills {
        user: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        #[serde(rename = "aggregateByTime")]
        aggregate_by_time: Option<bool>,
    },
    /// User funding payments.
    UserFundings { user: String },
    /// User ledger updates (non-funding).
    UserNonFundingLedgerUpdates { user: String },
    /// Active asset context (for perpetuals).
    ActiveAssetCtx { coin: Ustr },
    /// Active spot asset context.
    ActiveSpotAssetCtx { coin: Ustr },
    /// Active asset data for user.
    ActiveAssetData { user: String, coin: String },
    /// TWAP slice fills.
    UserTwapSliceFills { user: String },
    /// TWAP history.
    UserTwapHistory { user: String },
    /// Best bid/offer updates.
    Bbo { coin: Ustr },
    /// Default perp dex account state.
    ClearinghouseState { user: String },
    /// Spot balances and holds.
    SpotState {
        user: String,
        #[serde(default, rename = "isPortfolioMargin")]
        is_portfolio_margin: bool,
    },
}

/// Post request wrapper for info and action requests.
#[derive(Clone, Debug, Serialize)]
#[serde(tag = "type")]
#[serde(rename_all = "lowercase")]
pub enum PostRequest {
    /// Info request (no signature required).
    Info { payload: serde_json::Value },
    /// Action request (requires signature).
    Action {
        payload: HyperliquidExchangeRequest<HyperliquidExchangeAction>,
    },
}

/// Action payload with signature.
#[derive(Clone, Debug, Serialize)]
pub struct ActionPayload {
    pub action: ActionRequest,
    pub nonce: u64,
    pub signature: SignatureData,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(rename = "vaultAddress")]
    pub vault_address: Option<String>,
}

/// Signature data.
#[derive(Clone, Debug, Serialize)]
pub struct SignatureData {
    pub r: SecretString,
    pub s: SecretString,
    pub v: SecretString,
}

/// Action request types.
///
/// Fast-cancel flags are serialized only when true.
#[derive(Clone, Debug, Serialize)]
#[serde(tag = "type")]
#[serde(rename_all = "lowercase")]
pub enum ActionRequest {
    /// Place orders.
    Order {
        orders: Vec<OrderRequest>,
        grouping: String,
    },
    /// Cancel orders.
    Cancel {
        cancels: Vec<CancelRequest>,
        #[serde(rename = "f", skip_serializing_if = "is_false_or_none")]
        fast: Option<bool>,
    },
    /// Cancel orders by client order ID.
    CancelByCloid {
        cancels: Vec<CancelByCloidRequest>,
        #[serde(rename = "f", skip_serializing_if = "is_false_or_none")]
        fast: Option<bool>,
    },
    /// Modify orders.
    Modify { modifies: Vec<ModifyRequest> },
}

impl ActionRequest {
    /// Create a simple order action with default "na" grouping
    ///
    /// # Example
    /// ```ignore
    /// let action = ActionRequest::order(vec![order1, order2], "na");
    /// ```
    pub fn order(orders: Vec<OrderRequest>, grouping: impl Into<String>) -> Self {
        Self::Order {
            orders,
            grouping: grouping.into(),
        }
    }

    /// Create a cancel action for multiple orders
    ///
    /// # Example
    /// ```ignore
    /// let action = ActionRequest::cancel(vec![
    ///     CancelRequest { a: 0, o: 12345 },
    ///     CancelRequest { a: 1, o: 67890 },
    /// ]);
    /// ```
    pub fn cancel(cancels: Vec<CancelRequest>) -> Self {
        Self::Cancel {
            cancels,
            fast: None,
        }
    }

    /// Create a cancel-by-cloid action
    ///
    /// # Example
    /// ```ignore
    /// let action = ActionRequest::cancel_by_cloid(vec![
    ///     CancelByCloidRequest { asset: 0, cloid: "order-1".to_string() },
    /// ]);
    /// ```
    pub fn cancel_by_cloid(cancels: Vec<CancelByCloidRequest>) -> Self {
        Self::CancelByCloid {
            cancels,
            fast: None,
        }
    }

    /// Create a modify action for multiple orders
    ///
    /// # Example
    /// ```ignore
    /// let action = ActionRequest::modify(vec![
    ///     ModifyRequest { oid: 12345, order: new_order },
    /// ]);
    /// ```
    pub fn modify(modifies: Vec<ModifyRequest>) -> Self {
        Self::Modify { modifies }
    }
}

/// Order placement request.
#[derive(Clone, Debug, Serialize, Builder)]
pub struct OrderRequest {
    /// Asset ID.
    pub a: u32,
    /// Buy side (true = buy, false = sell).
    pub b: bool,
    /// Price.
    pub p: String,
    /// Size.
    pub s: String,
    /// Reduce only.
    pub r: bool,
    /// Order type.
    pub t: OrderTypeRequest,
    /// Client order ID (optional).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub c: Option<String>,
}

/// Order type in request format.
#[derive(Clone, Debug, Serialize)]
#[serde(tag = "type")]
#[serde(rename_all = "lowercase")]
pub enum OrderTypeRequest {
    Limit {
        tif: TimeInForceRequest,
    },
    Trigger {
        #[serde(rename = "isMarket")]
        is_market: bool,
        #[serde(rename = "triggerPx")]
        trigger_px: String,
        tpsl: TpSlRequest,
    },
}

/// Time in force in request format.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "PascalCase")]
pub enum TimeInForceRequest {
    Alo,
    Ioc,
    Gtc,
}

/// TP/SL in request format.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum TpSlRequest {
    Tp,
    Sl,
}

/// Cancel order request.
#[derive(Clone, Debug, Serialize)]
pub struct CancelRequest {
    /// Asset ID.
    pub a: u32,
    /// Order ID.
    pub o: u64,
}

/// Cancel by client order ID request.
#[derive(Clone, Debug, Serialize)]
pub struct CancelByCloidRequest {
    /// Asset ID.
    pub asset: u32,
    /// Client order ID.
    pub cloid: String,
}

/// Modify order request.
#[derive(Clone, Debug, Serialize)]
pub struct ModifyRequest {
    /// Order ID.
    pub oid: u64,
    /// New order details.
    pub order: OrderRequest,
}

/// Subscription response data wrapper.
#[derive(Clone, Debug, Deserialize)]
pub struct SubscriptionResponseData {
    pub method: String,
    pub subscription: SubscriptionRequest,
}

/// Inbound WebSocket message from Hyperliquid server.
#[derive(Clone, Debug, Deserialize)]
#[serde(remote = "Self", tag = "channel")]
#[serde(rename_all = "camelCase")]
pub enum HyperliquidWsMessage {
    /// Subscription confirmation.
    SubscriptionResponse { data: SubscriptionResponseData },
    /// Post request response.
    Post { data: PostResponse },
    /// All mid prices.
    AllMids { data: AllMidsData },
    /// Aggregate asset contexts across all perp dexes.
    AllDexsAssetCtxs { data: WsAllDexsAssetCtxsData },
    /// Notifications.
    Notification { data: NotificationData },
    /// Web data.
    WebData2 { data: serde_json::Value },
    /// Candlestick data.
    Candle { data: CandleData },
    /// Level 2 order book.
    L2Book { data: WsBookData },
    /// Compact book snapshot or compressed update.
    #[serde(rename = "l2")]
    L2 { data: WsCompactBookData },
    /// Trade updates.
    Trades { data: Vec<WsTradeData> },
    /// Order updates.
    OrderUpdates { data: Vec<WsOrderData> },
    /// User events.
    UserEvents { data: WsUserEventData },
    /// Generic user channel (Hyperliquid sends fills/events on this channel).
    #[serde(rename = "user")]
    User { data: WsUserEventData },
    /// User fills.
    UserFills { data: WsUserFillsData },
    /// User funding payments.
    UserFundings { data: WsUserFundingsData },
    /// User ledger updates.
    UserNonFundingLedgerUpdates { data: serde_json::Value },
    /// Active asset context.
    ActiveAssetCtx { data: WsActiveAssetCtxData },
    /// Active spot asset context (same data as `ActiveAssetCtx`, different channel name).
    ActiveSpotAssetCtx { data: WsActiveAssetCtxData },
    /// Active asset data.
    ActiveAssetData { data: WsActiveAssetData },
    /// TWAP slice fills.
    UserTwapSliceFills { data: WsUserTwapSliceFillsData },
    /// TWAP history.
    UserTwapHistory { data: WsUserTwapHistoryData },
    /// Best bid/offer.
    Bbo { data: WsBboData },
    /// Error response.
    Error { data: String },
    /// Pong response.
    Pong,
    /// Default perp dex account state.
    ClearinghouseState { data: WsClearinghouseState },
    /// Spot balances and holds.
    SpotState { data: WsSpotState },
}

impl<'de> Deserialize<'de> for HyperliquidWsMessage {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = Box::<RawValue>::deserialize(deserializer)?;
        decode_ws_message(raw.get()).map_err(D::Error::custom)
    }
}

pub(crate) fn decode_ws_message(text: &str) -> serde_json::Result<HyperliquidWsMessage> {
    let header: WsMessageHeader = serde_json::from_str(text)?;
    decode_ws_message_body(text, &header.channel)
}

pub(super) fn decode_ws_message_with_dex(
    text: &str,
) -> serde_json::Result<(HyperliquidWsMessage, Option<Cow<'_, str>>)> {
    let header: WsMessageHeader = serde_json::from_str(text)?;
    if header.channel == "allMids" {
        let message: WsAllMidsMessage<'_> = serde_json::from_str(text)?;
        let WsAllMidsData { dex, mids } = message.data;
        let data = AllMidsData { mids };
        return Ok((HyperliquidWsMessage::AllMids { data }, Some(dex)));
    }

    let message = decode_ws_message_body(text, &header.channel)?;
    Ok((message, None))
}

fn decode_ws_message_body(text: &str, channel: &str) -> serde_json::Result<HyperliquidWsMessage> {
    // Tagged enum buffering loses raw numeric tokens; parse active asset data directly
    if channel == "activeAssetData" {
        let message: WsActiveAssetDataMessage = serde_json::from_str(text)?;
        return Ok(HyperliquidWsMessage::ActiveAssetData { data: message.data });
    }

    if channel == "l2" {
        let message: WsCompactBookMessage = serde_json::from_str(text)?;
        return Ok(HyperliquidWsMessage::L2 { data: message.data });
    }

    HyperliquidWsMessage::deserialize(&mut serde_json::Deserializer::from_str(text))
}

#[derive(Deserialize)]
pub(super) struct WsMessageHeader<'a> {
    #[serde(borrow)]
    pub channel: Cow<'a, str>,
}

#[derive(Deserialize)]
struct WsAllMidsMessage<'a> {
    #[serde(borrow, deserialize_with = "deserialize_all_mids_data")]
    data: WsAllMidsData<'a>,
}

#[derive(Deserialize)]
struct WsAllMidsData<'a> {
    #[serde(default, borrow)]
    dex: Cow<'a, str>,
    mids: AHashMap<Ustr, String>,
}

fn deserialize_all_mids_data<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<WsAllMidsData<'de>, D::Error> {
    struct AllMidsDataVisitor;

    impl<'de> Visitor<'de> for AllMidsDataVisitor {
        type Value = WsAllMidsData<'de>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("an allMids data object")
        }

        fn visit_map<M: MapAccess<'de>>(self, map: M) -> Result<Self::Value, M::Error> {
            WsAllMidsData::deserialize(MapAccessDeserializer::new(map))
        }
    }

    deserializer.deserialize_map(AllMidsDataVisitor)
}

#[derive(Deserialize)]
struct WsActiveAssetDataMessage {
    data: WsActiveAssetData,
}

#[derive(Deserialize)]
struct WsCompactBookMessage {
    data: WsCompactBookData,
}

/// Perp account snapshot from the clearinghouse state channel.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WsClearinghouseState {
    #[serde(deserialize_with = "deserialize_clearinghouse_state")]
    pub clearinghouse_state: ClearinghouseState,
}

fn deserialize_clearinghouse_state<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<ClearinghouseState, D::Error> {
    let state = ClearinghouseState::deserialize(deserializer)?;
    if state.cross_margin_summary.is_none() {
        return Err(D::Error::missing_field("crossMarginSummary"));
    }

    if state.withdrawable.is_none() {
        return Err(D::Error::missing_field("withdrawable"));
    }

    Ok(state)
}

/// Spot account snapshot from the spot state channel.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WsSpotState {
    #[serde(deserialize_with = "deserialize_spot_state")]
    pub spot_state: SpotClearinghouseState,
}

fn deserialize_spot_state<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<SpotClearinghouseState, D::Error> {
    let value = serde_json::Value::deserialize(deserializer)?;
    if value.get("balances").is_none() {
        return Err(D::Error::missing_field("balances"));
    }

    serde_json::from_value(value).map_err(D::Error::custom)
}

/// Post response data.
#[derive(Clone, Debug, Deserialize)]
pub struct PostResponse {
    pub id: u64,
    pub response: PostResponsePayload,
}

/// Post response payload.
#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "type")]
#[serde(rename_all = "lowercase")]
pub enum PostResponsePayload {
    Info { payload: serde_json::Value },
    Action { payload: serde_json::Value },
    Error { payload: String },
}

/// All mid prices data.
#[derive(Clone, Debug, Deserialize)]
pub struct AllMidsData {
    pub mids: AHashMap<Ustr, String>,
}

/// `allDexsAssetCtxs` data payload.
#[derive(Clone, Debug, Deserialize)]
pub struct WsAllDexsAssetCtxsData {
    pub ctxs: Vec<(String, Vec<PerpsAssetCtx>)>,
}

/// Notification data.
#[derive(Clone, Debug, Deserialize)]
pub struct NotificationData {
    pub notification: String,
}

/// Candlestick data.
#[derive(Clone, Debug, Deserialize)]
pub struct CandleData {
    /// Open time (millis).
    pub t: u64,
    /// Close time (millis).
    #[serde(rename = "T")]
    pub close_time: u64,
    /// Symbol.
    pub s: Ustr,
    /// Interval.
    pub i: Ustr,
    /// Open price.
    #[serde(deserialize_with = "deserialize_decimal_from_str")]
    pub o: Decimal,
    /// Close price.
    #[serde(deserialize_with = "deserialize_decimal_from_str")]
    pub c: Decimal,
    /// High price.
    #[serde(deserialize_with = "deserialize_decimal_from_str")]
    pub h: Decimal,
    /// Low price.
    #[serde(deserialize_with = "deserialize_decimal_from_str")]
    pub l: Decimal,
    /// Volume.
    #[serde(deserialize_with = "deserialize_decimal_from_str")]
    pub v: Decimal,
    /// Number of trades.
    pub n: u32,
}

/// WebSocket book data.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WsBookData {
    pub coin: Ustr,
    pub levels: [Vec<WsLevelData>; 2], // [bids, asks]
    pub time: u64,
}

/// Compact order book wire payload.
#[derive(Clone, Debug)]
pub enum WsCompactBookData {
    Snapshot(WsBookData),
    Update(WsCompactBookUpdate),
}

impl<'de> Deserialize<'de> for WsCompactBookData {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct WireData<'a> {
            s: Option<WsBookData>,
            #[serde(borrow)]
            c: Option<CompactBookEncoded<'a>>,
            u: Option<WsCompactBookUpdate>,
        }

        let data = WireData::deserialize(deserializer)?;

        match (data.s, data.c, data.u) {
            (Some(snapshot), _, _) => Ok(Self::Snapshot(snapshot)),
            (_, Some(compressed), _) => super::l2::decode_update(&compressed.0)
                .map(Self::Update)
                .map_err(D::Error::custom),
            (_, _, Some(update)) => Ok(Self::Update(update)),
            _ => Err(D::Error::custom("Expected compact book snapshot or update")),
        }
    }
}

// The newtype lets serde borrow the string inside an optional payload
#[derive(Deserialize)]
struct CompactBookEncoded<'a>(#[serde(borrow)] Cow<'a, str>);

/// Indexed changes to the previous compact book.
#[derive(Clone, Debug, Deserialize)]
pub struct WsCompactBookUpdate {
    #[serde(rename = "c")]
    pub coin: Ustr,
    #[serde(rename = "t")]
    pub time: u64,
    #[serde(rename = "l")]
    pub levels: [Vec<WsCompactLevelUpdate>; 2],
    #[serde(rename = "r")]
    pub removed: [Vec<usize>; 2],
}

/// Replacement price and quantity for a compact book level.
#[derive(Clone, Debug, Deserialize)]
pub struct WsCompactLevelUpdate {
    #[serde(rename = "p", deserialize_with = "deserialize_decimal_from_str")]
    pub px: Decimal,
    #[serde(rename = "s", deserialize_with = "deserialize_decimal_from_str")]
    pub sz: Decimal,
}

/// WebSocket level data.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WsLevelData {
    /// Price.
    #[serde(
        deserialize_with = "deserialize_decimal_from_str",
        serialize_with = "serialize_decimal_as_str"
    )]
    pub px: Decimal,
    /// Size.
    #[serde(
        deserialize_with = "deserialize_decimal_from_str",
        serialize_with = "serialize_decimal_as_str"
    )]
    pub sz: Decimal,
    /// Number of orders.
    pub n: u32,
}

/// WebSocket trade data.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WsTradeData {
    pub coin: Ustr,
    pub side: HyperliquidSide,
    #[serde(
        deserialize_with = "deserialize_decimal_from_str",
        serialize_with = "serialize_decimal_as_str"
    )]
    pub px: Decimal,
    #[serde(
        deserialize_with = "deserialize_decimal_from_str",
        serialize_with = "serialize_decimal_as_str"
    )]
    pub sz: Decimal,
    pub hash: String,
    pub time: u64,
    pub tid: u64,
    pub users: [String; 2], // [buyer, seller]
}

/// WebSocket order data.
#[derive(Clone, Debug, Deserialize)]
pub struct WsOrderData {
    pub order: WsBasicOrderData,
    pub status: HyperliquidOrderStatusEnum,
    #[serde(rename = "statusTimestamp")]
    pub status_timestamp: u64,
}

/// Basic order data.
#[derive(Clone, Debug, Deserialize)]
pub struct WsBasicOrderData {
    pub coin: Ustr,
    pub side: HyperliquidSide,
    #[serde(rename = "limitPx", deserialize_with = "deserialize_decimal_from_str")]
    pub limit_px: Decimal,
    #[serde(deserialize_with = "deserialize_decimal_from_str")]
    pub sz: Decimal,
    pub oid: u64,
    pub timestamp: u64,
    #[serde(rename = "origSz", deserialize_with = "deserialize_decimal_from_str")]
    pub orig_sz: Decimal,
    pub cloid: Option<String>,
    pub tif: Option<HyperliquidTimeInForce>,
    #[serde(rename = "reduceOnly")]
    pub reduce_only: Option<bool>,
    /// Trigger price for conditional orders (stop/take-profit).
    #[serde(
        rename = "triggerPx",
        default,
        deserialize_with = "deserialize_optional_decimal_from_str"
    )]
    pub trigger_px: Option<Decimal>,
    /// Whether this is a market or limit trigger order.
    #[serde(rename = "isMarket")]
    pub is_market: Option<bool>,
    /// Take-profit or stop-loss indicator.
    pub tpsl: Option<HyperliquidTpSl>,
    /// Whether the trigger has been activated.
    #[serde(rename = "triggerActivated")]
    pub trigger_activated: Option<bool>,
    /// Trailing stop parameters if applicable.
    #[serde(rename = "trailingStop")]
    pub trailing_stop: Option<WsTrailingStopData>,
    /// Venue order type label (for example `"Stop Market"`), present on REST order rows
    /// such as `frontendOpenOrders`, which omit `tpsl` and `isMarket`.
    #[serde(rename = "orderType", default)]
    pub order_type: Option<String>,
}

/// Trailing stop offset type.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TrailingOffsetType {
    /// Price offset.
    Price,
    /// Percentage offset.
    Percentage,
    /// Basis points offset.
    BasisPoints,
}

impl TrailingOffsetType {
    /// Format the offset value with the appropriate unit.
    pub fn format_offset(&self, offset: &str) -> String {
        match self {
            Self::Price => offset.to_string(),
            Self::Percentage => format!("{offset}%"),
            Self::BasisPoints => format!("{offset} bps"),
        }
    }
}

/// Trailing stop data from WebSocket.
#[derive(Clone, Debug, Deserialize)]
pub struct WsTrailingStopData {
    /// Trailing offset value.
    #[serde(deserialize_with = "deserialize_decimal_from_str")]
    pub offset: Decimal,
    /// Offset type.
    #[serde(rename = "offsetType")]
    pub offset_type: TrailingOffsetType,
    /// Current callback price (highest/lowest price reached).
    #[serde(
        rename = "callbackPrice",
        default,
        deserialize_with = "deserialize_optional_decimal_from_str"
    )]
    pub callback_price: Option<Decimal>,
}

/// WebSocket user event data.
#[derive(Clone, Debug, Deserialize)]
#[serde(untagged)]
pub enum WsUserEventData {
    Fills {
        fills: Vec<WsFillData>,
    },
    Funding {
        funding: WsUserFundingData,
    },
    Liquidation {
        liquidation: WsLiquidationData,
    },
    NonUserCancel {
        #[serde(rename = "nonUserCancel")]
        non_user_cancel: Vec<WsNonUserCancelData>,
    },
    /// Trigger order activated (moved from pending to active).
    TriggerActivated {
        #[serde(rename = "triggerActivated")]
        trigger_activated: WsTriggerActivatedData,
    },
    /// Trigger order executed (trigger price reached, order placed).
    TriggerTriggered {
        #[serde(rename = "triggerTriggered")]
        trigger_triggered: WsTriggerTriggeredData,
    },
}

/// WebSocket fill data.
#[derive(Clone, Debug, Deserialize)]
pub struct WsFillData {
    pub coin: Ustr,
    #[serde(deserialize_with = "deserialize_decimal_from_str")]
    pub px: Decimal,
    #[serde(deserialize_with = "deserialize_decimal_from_str")]
    pub sz: Decimal,
    pub side: HyperliquidSide,
    pub time: u64,
    #[serde(
        rename = "startPosition",
        deserialize_with = "deserialize_decimal_from_str"
    )]
    pub start_position: Decimal,
    pub dir: HyperliquidFillDirection,
    #[serde(
        rename = "closedPnl",
        deserialize_with = "deserialize_decimal_from_str"
    )]
    pub closed_pnl: Decimal,
    pub hash: String,
    pub oid: u64,
    pub crossed: bool,
    #[serde(deserialize_with = "deserialize_decimal_from_str")]
    pub fee: Decimal,
    pub tid: u64,
    #[serde(default)]
    pub liquidation: Option<FillLiquidationData>,
    #[serde(rename = "feeToken")]
    pub fee_token: Ustr,
    #[serde(
        rename = "builderFee",
        default,
        deserialize_with = "deserialize_optional_decimal_from_str"
    )]
    pub builder_fee: Option<Decimal>,
    /// Client order ID (hex string with 0x prefix).
    pub cloid: Option<String>,
    /// TWAP order ID if this fill is part of a TWAP order.
    #[serde(rename = "twapId")]
    pub twap_id: Option<serde_json::Value>,
}

/// Fill liquidation data.
#[derive(Clone, Debug, Deserialize)]
pub struct FillLiquidationData {
    #[serde(rename = "liquidatedUser")]
    pub liquidated_user: Option<String>,
    #[serde(rename = "markPx", deserialize_with = "deserialize_decimal_from_str")]
    pub mark_px: Decimal,
    pub method: HyperliquidLiquidationMethod,
}

/// WebSocket user funding data.
#[derive(Clone, Debug, Deserialize)]
pub struct WsUserFundingData {
    pub time: u64,
    pub coin: Ustr,
    #[serde(deserialize_with = "deserialize_decimal_from_str")]
    pub usdc: Decimal,
    #[serde(deserialize_with = "deserialize_decimal_from_str")]
    pub szi: Decimal,
    #[serde(
        rename = "fundingRate",
        deserialize_with = "deserialize_decimal_from_str"
    )]
    pub funding_rate: Decimal,
}

/// WebSocket liquidation data.
#[derive(Clone, Debug, Deserialize)]
pub struct WsLiquidationData {
    pub lid: u64,
    pub liquidator: String,
    pub liquidated_user: String,
    #[serde(deserialize_with = "deserialize_decimal_from_str")]
    pub liquidated_ntl_pos: Decimal,
    #[serde(deserialize_with = "deserialize_decimal_from_str")]
    pub liquidated_account_value: Decimal,
}

/// WebSocket non-user cancel data.
#[derive(Clone, Debug, Deserialize)]
pub struct WsNonUserCancelData {
    pub coin: Ustr,
    pub oid: u64,
}

/// Trigger order activated event data.
#[derive(Clone, Debug, Deserialize)]
pub struct WsTriggerActivatedData {
    pub coin: Ustr,
    pub oid: u64,
    pub time: u64,
    #[serde(
        rename = "triggerPx",
        deserialize_with = "deserialize_decimal_from_str"
    )]
    pub trigger_px: Decimal,
    pub tpsl: HyperliquidTpSl,
}

/// Trigger order triggered event data.
#[derive(Clone, Debug, Deserialize)]
pub struct WsTriggerTriggeredData {
    pub coin: Ustr,
    pub oid: u64,
    pub time: u64,
    #[serde(
        rename = "triggerPx",
        deserialize_with = "deserialize_decimal_from_str"
    )]
    pub trigger_px: Decimal,
    #[serde(rename = "marketPx", deserialize_with = "deserialize_decimal_from_str")]
    pub market_px: Decimal,
    pub tpsl: HyperliquidTpSl,
    /// Order ID of the resulting market/limit order after trigger.
    #[serde(rename = "resultingOid")]
    pub resulting_oid: Option<u64>,
}

/// WebSocket user fills data.
#[derive(Clone, Debug, Deserialize)]
pub struct WsUserFillsData {
    #[serde(rename = "isSnapshot")]
    pub is_snapshot: Option<bool>,
    pub user: String,
    pub fills: Vec<WsFillData>,
}

/// WebSocket user fundings data.
#[derive(Clone, Debug, Deserialize)]
pub struct WsUserFundingsData {
    #[serde(rename = "isSnapshot")]
    pub is_snapshot: Option<bool>,
    pub user: String,
    pub fundings: Vec<WsUserFundingData>,
}

/// WebSocket active asset context data.
#[derive(Clone, Debug, Deserialize)]
#[serde(untagged)]
pub enum WsActiveAssetCtxData {
    Perp { coin: Ustr, ctx: PerpsAssetCtx },
    Spot { coin: Ustr, ctx: SpotAssetCtx },
}

/// Shared asset context fields.
#[derive(Clone, Debug, Deserialize)]
pub struct SharedAssetCtx {
    #[serde(
        rename = "dayNtlVlm",
        deserialize_with = "deserialize_decimal_from_str"
    )]
    pub day_ntl_vlm: Decimal,
    #[serde(
        rename = "prevDayPx",
        deserialize_with = "deserialize_decimal_from_str"
    )]
    pub prev_day_px: Decimal,
    #[serde(rename = "markPx", deserialize_with = "deserialize_decimal_from_str")]
    pub mark_px: Decimal,
    #[serde(
        rename = "midPx",
        default,
        deserialize_with = "deserialize_optional_decimal_from_str"
    )]
    pub mid_px: Option<Decimal>,
    #[serde(rename = "impactPxs")]
    pub impact_pxs: Option<Vec<Decimal>>,
    #[serde(
        rename = "dayBaseVlm",
        default,
        deserialize_with = "deserialize_optional_decimal_from_str"
    )]
    pub day_base_vlm: Option<Decimal>,
}

/// Perps asset context.
#[derive(Clone, Debug, Deserialize)]
pub struct PerpsAssetCtx {
    #[serde(flatten)]
    pub shared: SharedAssetCtx,
    #[serde(deserialize_with = "deserialize_decimal_from_str")]
    pub funding: Decimal,
    #[serde(
        rename = "openInterest",
        deserialize_with = "deserialize_decimal_from_str"
    )]
    pub open_interest: Decimal,
    #[serde(rename = "oraclePx", deserialize_with = "deserialize_decimal_from_str")]
    pub oracle_px: Decimal,
    #[serde(default, deserialize_with = "deserialize_optional_decimal_from_str")]
    pub premium: Option<Decimal>,
}

/// Spot asset context.
#[derive(Clone, Debug, Deserialize)]
pub struct SpotAssetCtx {
    #[serde(flatten)]
    pub shared: SharedAssetCtx,
    #[serde(
        rename = "circulatingSupply",
        deserialize_with = "deserialize_decimal_from_str"
    )]
    pub circulating_supply: Decimal,
}

/// WebSocket active asset data.
#[derive(Clone, Debug, Deserialize)]
pub struct WsActiveAssetData {
    pub user: String,
    pub coin: Ustr,
    pub leverage: LeverageInfo,
    #[serde(rename = "maxTradeSzs", deserialize_with = "deserialize_trade_limits")]
    pub max_trade_szs: [Decimal; 2],
    #[serde(
        rename = "availableToTrade",
        deserialize_with = "deserialize_trade_limits"
    )]
    pub available_to_trade: [Decimal; 2],
}

fn deserialize_trade_limits<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<[Decimal; 2], D::Error> {
    <[DecimalToken; 2]>::deserialize(deserializer).map(|values| values.map(|value| value.0))
}

#[derive(Deserialize)]
struct DecimalToken(#[serde(deserialize_with = "decimal::deserialize_json")] Decimal);

/// WebSocket TWAP slice fills data.
#[derive(Clone, Debug, Deserialize)]
pub struct WsUserTwapSliceFillsData {
    #[serde(rename = "isSnapshot")]
    pub is_snapshot: Option<bool>,
    pub user: String,
    #[serde(rename = "twapSliceFills")]
    pub twap_slice_fills: Vec<WsTwapSliceFillData>,
}

/// TWAP slice fill data.
#[derive(Clone, Debug, Deserialize)]
pub struct WsTwapSliceFillData {
    pub fill: WsFillData,
    #[serde(rename = "twapId")]
    pub twap_id: u64,
}

/// WebSocket TWAP history data.
#[derive(Clone, Debug, Deserialize)]
pub struct WsUserTwapHistoryData {
    #[serde(rename = "isSnapshot")]
    pub is_snapshot: Option<bool>,
    pub user: String,
    pub history: Vec<WsTwapHistoryData>,
}

/// TWAP history data.
#[derive(Clone, Debug, Deserialize)]
pub struct WsTwapHistoryData {
    pub state: TwapStateData,
    pub status: TwapStatusData,
    pub time: u64,
    #[serde(default, rename = "twapId")]
    pub twap_id: Option<u64>,
}

/// TWAP state data.
#[derive(Clone, Debug, Deserialize)]
pub struct TwapStateData {
    pub coin: Ustr,
    pub user: String,
    pub side: HyperliquidSide,
    /// Venue may send a JSON string or number.
    #[serde(deserialize_with = "deserialize_decimal")]
    pub sz: Decimal,
    #[serde(rename = "executedSz", deserialize_with = "deserialize_decimal")]
    pub executed_sz: Decimal,
    #[serde(rename = "executedNtl", deserialize_with = "deserialize_decimal")]
    pub executed_ntl: Decimal,
    pub minutes: u32,
    #[serde(rename = "reduceOnly")]
    pub reduce_only: bool,
    pub randomize: bool,
    pub timestamp: u64,
}

/// TWAP status data.
#[derive(Clone, Debug, Deserialize)]
pub struct TwapStatusData {
    pub status: HyperliquidTwapStatus,
    /// Present when `status` is `error`; otherwise often omitted.
    #[serde(default)]
    pub description: String,
}

/// WebSocket BBO data.
#[derive(Clone, Debug, Deserialize)]
pub struct WsBboData {
    pub coin: Ustr,
    pub time: u64,
    pub bbo: [Option<WsLevelData>; 2], // [bid, ask]
}

/// Nautilus WebSocket message wrapper for routing to execution engine.
///
/// Wraps parsed messages from the handler.
///
/// All parsing happens in the handler layer, with parsed Nautilus domain objects.
/// passed through to the Python layer.
#[derive(Clone, Debug)]
pub enum NautilusWsMessage {
    /// Execution reports (order status and fills).
    ExecutionReports(Vec<ExecutionReport>),
    /// Parsed trade ticks.
    Trades(Vec<TradeTick>),
    /// Parsed quote tick (from BBO).
    Quote(QuoteTick),
    /// Parsed order book deltas.
    Deltas(OrderBookDeltas),
    /// Reconstructed compact book, retaining whether the venue supplied a snapshot.
    CompactBook {
        deltas: OrderBookDeltas,
        depth: Option<Box<OrderBookDepth>>,
        is_snapshot: bool,
        output_gate: SnapshotGate,
    },
    /// Parsed order book depth-10 snapshot.
    Depth(Box<OrderBookDepth>),
    /// An order book frame that failed to parse, leaving the instrument's book out of sync.
    BookInvalid {
        instrument_id: InstrumentId,
        output_gate: Option<SnapshotGate>,
    },
    /// Parsed candle/bar.
    Candle(Bar),
    /// Mark price update.
    MarkPrice(MarkPriceUpdate),
    /// Index price update.
    IndexPrice(IndexPriceUpdate),
    /// Funding rate update.
    FundingRate(FundingRateUpdate),
    /// Custom data (e.g. allMids).
    CustomData(Data),
    /// Error occurred.
    Error(String),
    /// WebSocket reconnected.
    Reconnected,
    /// Default perp dex account state.
    ClearinghouseState(ClearinghouseState),
    /// Spot balances and holds.
    SpotState(SpotClearinghouseState),
}

/// Execution report wrapper for order status and fill reports.
///
/// This enum allows both order status updates and fill reports.
/// to be sent through the execution engine.
#[derive(Clone, Debug)]
#[allow(
    clippy::large_enum_variant,
    reason = "the variant size gap only crosses the threshold when high-precision widens the raw types"
)]
pub enum ExecutionReport {
    /// Order status report.
    Order(OrderStatusReport),
    /// Fill report.
    Fill(FillReport),
}

#[cfg(test)]
mod tests {
    use rstest::rstest;
    use rust_decimal_macros::dec;
    use serde_json;

    use super::*;
    use crate::common::enums::HyperliquidLeverageType;

    #[rstest]
    #[case(serde_json::Value::Null)]
    #[case(serde_json::json!(42))]
    fn test_all_mids_rejects_invalid_wire_selectors(#[case] dex: serde_json::Value) {
        let mut frame: serde_json::Value =
            serde_json::from_str(include_str!("../../test_data/ws_allmids_xyz.json")).unwrap();
        frame["data"]["dex"] = dex;
        let text = frame.to_string();

        assert!(decode_ws_message_with_dex(&text).is_err());

        let HyperliquidWsMessage::AllMids { data } = serde_json::from_str(&text).unwrap() else {
            panic!("expected public allMids message");
        };

        assert_eq!(
            data.mids,
            AHashMap::from_iter([
                (Ustr::from("xyz:NVDA"), "212.925".to_owned()),
                (Ustr::from("xyz:TSLA"), "250.0".to_owned()),
                (Ustr::from("xyz:XYZ100"), "26482.5".to_owned()),
            ]),
        );
    }

    #[rstest]
    fn test_all_mids_rejects_positional_wire_data() {
        let mut frame: serde_json::Value =
            serde_json::from_str(include_str!("../../test_data/ws_allmids_xyz.json")).unwrap();
        frame["data"] = serde_json::json!([frame["data"]["dex"], frame["data"]["mids"]]);

        assert!(decode_ws_message_with_dex(&frame.to_string()).is_err());
    }

    #[rstest]
    fn compact_l2_borrows_plain_encoded_payload_and_owns_escaped_payload() {
        let plain: CompactBookEncoded = serde_json::from_str(r#""YWJj""#).unwrap();
        assert!(matches!(plain.0, Cow::Borrowed("YWJj")));
        let escaped: CompactBookEncoded = serde_json::from_str(r#""YW\u004aj""#).unwrap();
        assert!(matches!(escaped.0, Cow::Owned(ref value) if value == "YWJj"));
    }

    #[rstest]
    fn compact_l2_decodes_snapshot_and_expanded_update_without_precision_loss() {
        let snapshot = r#"{"data":{"s":{"coin":"xyz:NVDA","time":100,"levels":[
            [{"px":"123456789012345.12345678","sz":"0.1234567890123456789012345678","n":1}],[]
        ]}},"channel":"l2"}"#;
        let HyperliquidWsMessage::L2 {
            data: WsCompactBookData::Snapshot(book),
        } = decode_ws_message(snapshot).unwrap()
        else {
            panic!("expected compact snapshot");
        };
        assert_eq!(book.coin, Ustr::from("xyz:NVDA"));
        assert_eq!(book.levels[0][0].px, dec!(123456789012345.12345678));
        assert_eq!(book.levels[0][0].sz, dec!(0.1234567890123456789012345678));

        let update = r#"{"channel":"l2","data":{"u":{"c":"xyz:NVDA","t":100,
            "r":[[0],[]],"l":[[{"p":"123456789012345.12345679","s":"2"}],[]]
        }}}"#;
        let HyperliquidWsMessage::L2 {
            data: WsCompactBookData::Update(update),
        } = serde_json::from_str(update).unwrap()
        else {
            panic!("expected compact update");
        };
        assert_eq!(update.time, book.time);
        assert_eq!(update.removed[0], vec![0]);
        assert_eq!(update.levels[0][0].px, dec!(123456789012345.12345679));
    }

    #[rstest]
    #[case::plain(false)]
    #[case::json_escaped(true)]
    fn compact_l2_decodes_captured_compressed_update(#[case] escaped: bool) {
        let capture: serde_json::Value =
            serde_json::from_str(include_str!("../../test_data/ws_l2_capture.json")).unwrap();
        let encoded = capture["update"]["data"]["c"].as_str().unwrap();
        let encoded = if escaped {
            encoded
                .chars()
                .map(|c| format!("\\u{:04x}", c as u32))
                .collect::<String>()
        } else {
            encoded.to_string()
        };
        let frame = format!(r#"{{"channel":"l2","data":{{"c":"{encoded}"}}}}"#);
        let HyperliquidWsMessage::L2 {
            data: WsCompactBookData::Update(update),
        } = decode_ws_message(&frame).unwrap()
        else {
            panic!("expected compressed compact update");
        };
        assert_eq!(update.coin, Ustr::from("BTC"));
        assert_eq!(update.time, 1_793_945_698_742);
        assert!(!update.levels[0].is_empty());
    }

    #[rstest]
    #[case("{}")]
    #[case(r#"{"c":42}"#)]
    #[case(r#"{"c":"!"}"#)]
    #[case(r#"{"c":"AAAA"}"#)]
    #[case(r#"{"s":{"coin":"BTC","time":100,"levels":[]}}"#)]
    #[case(r#"{"u":{"c":"BTC","t":100,"r":[[]],"l":[[],[]]}}"#)]
    fn compact_l2_rejects_unusable_payloads(#[case] payload: &str) {
        let frame = format!(r#"{{"channel":"l2","data":{payload}}}"#);
        assert!(decode_ws_message(&frame).is_err());
    }

    #[rstest]
    fn test_clearinghouse_state_accepts_zero_balances() {
        let mut frame: serde_json::Value =
            serde_json::from_str(include_str!("../../test_data/ws_account_states.json")).unwrap();
        let state = &mut frame["perp"]["data"]["clearinghouseState"];
        state["withdrawable"] = serde_json::json!("0");
        for field in [
            "accountValue",
            "totalNtlPos",
            "totalRawUsd",
            "totalMarginUsed",
        ] {
            state["crossMarginSummary"][field] = serde_json::json!("0");
        }

        let message = decode_ws_message(&frame["perp"].to_string()).unwrap();

        let HyperliquidWsMessage::ClearinghouseState { data } = message else {
            panic!("expected clearinghouse state");
        };

        let summary = data.clearinghouse_state.cross_margin_summary.unwrap();

        assert_eq!(data.clearinghouse_state.withdrawable, Some(Decimal::ZERO));
        assert_eq!(summary.account_value, Decimal::ZERO);
        assert_eq!(summary.total_ntl_pos, Decimal::ZERO);
        assert_eq!(summary.total_raw_usd, Decimal::ZERO);
        assert_eq!(summary.total_margin_used, Decimal::ZERO);
    }

    #[rstest]
    fn test_cancel_action_serialization(
        #[values(None, Some(false), Some(true))] fast: Option<bool>,
        #[values(false, true)] by_cloid: bool,
    ) {
        let (action, name) = if by_cloid {
            (
                ActionRequest::CancelByCloid {
                    cancels: vec![CancelByCloidRequest {
                        asset: 7,
                        cloid: "0x0123456789abcdef0123456789abcdef".to_string(),
                    }],
                    fast,
                },
                "ws_cancel_by_cloid",
            )
        } else {
            (
                ActionRequest::Cancel {
                    cancels: vec![CancelRequest { a: 7, o: 12345 }],
                    fast,
                },
                "cancel",
            )
        };

        let fixtures: serde_json::Value =
            serde_json::from_str(include_str!("../../test_data/cancel_actions.json")).unwrap();
        let expected = &fixtures[name][if fast == Some(true) { "fast" } else { "normal" }];
        let json = serde_json::to_value(&action).unwrap();
        let msgpack = rmp_serde::to_vec_named(&action).unwrap();

        assert_eq!(json, expected["json"]);
        assert_eq!(
            nautilus_core::hex::encode(msgpack),
            expected["msgpack"].as_str().unwrap()
        );
    }

    #[rstest]
    #[case("cross", HyperliquidLeverageType::Cross)]
    #[case("isolated", HyperliquidLeverageType::Isolated)]
    fn test_ws_active_asset_data_preserves_decimals(
        #[case] leverage_type: &str,
        #[case] expected_type: HyperliquidLeverageType,
        #[values("number", "string", "scientific")] encoding: &str,
        #[values(false, true)] serde_entry: bool,
        #[values(false, true)] channel_last: bool,
    ) {
        let max_trade_szs = [
            dec!(9007199254740993.01),
            dec!(0.0000000000000000000000000001),
        ];
        let available_to_trade = [
            dec!(0.1234567890123456789012345678),
            dec!(1234567890.1234567890123456789),
        ];
        let mut json = include_str!("../../test_data/ws_active_asset_data_decimal.json")
            .replace("\"cross\"", &format!("\"{leverage_type}\""));

        if encoding != "number" {
            for value in max_trade_szs.into_iter().chain(available_to_trade) {
                let text = value.to_string();

                let encoded = match encoding {
                    "string" => format!("\"{text}\""),
                    "scientific" => format!("{text}e0"),
                    _ => unreachable!(),
                };

                json = json.replace(&text, &encoded);
            }
        }

        if channel_last {
            json = json
                .replace("  \"channel\": \"activeAssetData\",\n", "")
                .trim_end()
                .strip_suffix('}')
                .unwrap()
                .to_string()
                + ",\"channel\":\"activeAssetData\"}";
        }

        let msg = if serde_entry {
            serde_json::from_str::<HyperliquidWsMessage>(&json).unwrap()
        } else {
            decode_ws_message(&json).unwrap()
        };

        let HyperliquidWsMessage::ActiveAssetData { data } = msg else {
            panic!("Expected ActiveAssetData message");
        };

        assert_eq!(data.user, "0x0000000000000000000000000000000000000001");
        assert_eq!(data.coin, "BTC");
        assert_eq!(data.leverage.leverage_type, expected_type);
        assert_eq!(data.leverage.value, 7);
        assert_eq!(data.max_trade_szs, max_trade_szs);
        assert_eq!(data.available_to_trade, available_to_trade);
    }

    #[rstest]
    #[case(
        "[1]",
        serde_json::error::Category::Data,
        "invalid length 1, expected an array of length 2"
    )]
    #[case(
        "[1, 2, 3]",
        serde_json::error::Category::Syntax,
        "trailing characters"
    )]
    #[case(
        "[null, 2]",
        serde_json::error::Category::Data,
        "invalid decimal significand"
    )]
    #[case(
        "[\"not-a-number\", 2]",
        serde_json::error::Category::Data,
        "invalid decimal exponent"
    )]
    #[case(
        "[\"\", 2]",
        serde_json::error::Category::Data,
        "invalid decimal significand"
    )]
    #[case(
        "[true, 2]",
        serde_json::error::Category::Data,
        "invalid decimal exponent"
    )]
    #[case(
        "[{}, 2]",
        serde_json::error::Category::Data,
        "invalid decimal significand"
    )]
    #[case(
        "[0.00000000000000000000000000001, 2]",
        serde_json::error::Category::Data,
        "Number has a high precision that can not be represented."
    )]
    fn test_ws_active_asset_data_rejects_invalid_trade_limits(
        #[values("maxTradeSzs", "availableToTrade")] field: &str,
        #[case] values: &str,
        #[case] category: serde_json::error::Category,
        #[case] expected: &str,
    ) {
        let mut json =
            include_str!("../../test_data/ws_active_asset_data_decimal.json").to_string();
        let key = format!("\"{field}\": ");
        let start = json.find(&key).unwrap() + key.len();
        let end = start + json[start..].find(']').unwrap() + 1;
        json.replace_range(start..end, values);
        let error = decode_ws_message(&json).unwrap_err();

        assert_eq!(error.classify(), category);
        assert_eq!(
            error.to_string().split(" at line ").next().unwrap(),
            expected
        );
    }

    #[rstest]
    #[case(r#"{"channel":"pong"}"#)]
    #[case(r#"{"channel":"p\u006fng"}"#)]
    fn test_decode_ws_message_pong(#[case] json: &str) {
        let message = decode_ws_message(json).unwrap();

        assert!(matches!(message, HyperliquidWsMessage::Pong));
    }

    #[rstest]
    #[case("{}", "missing field `channel`")]
    #[case(r#"{"channel":"activeAssetData"}"#, "missing field `data`")]
    #[case(
        r#"{"channel":"pong","channel":"activeAssetData"}"#,
        "duplicate field `channel`"
    )]
    fn test_decode_ws_message_rejects_invalid_envelope(#[case] json: &str, #[case] expected: &str) {
        let error = decode_ws_message(json).unwrap_err();

        assert_eq!(error.classify(), serde_json::error::Category::Data);
        assert_eq!(
            error.to_string().split(" at line ").next().unwrap(),
            expected
        );
    }

    #[rstest]
    fn test_ws_active_asset_ctx_preserves_decimals() {
        let json = include_str!("../../test_data/ws_active_asset_ctx_decimal.json");
        let msg: HyperliquidWsMessage = serde_json::from_str(json).unwrap();

        let HyperliquidWsMessage::ActiveAssetCtx {
            data: WsActiveAssetCtxData::Perp { coin, ctx },
        } = msg
        else {
            panic!("Expected perpetual ActiveAssetCtx message");
        };

        assert_eq!(coin, "BTC");
        assert_eq!(ctx.shared.day_ntl_vlm, dec!(1234567890.1234567890123456789));
        assert_eq!(ctx.shared.prev_day_px, dec!(49000.12345678901234567890123));
        assert_eq!(ctx.shared.mark_px, dec!(50000.12345678901234567890123));
        assert_eq!(ctx.shared.mid_px, Some(dec!(50001.12345678901234567890123)));
        assert_eq!(
            ctx.shared.impact_pxs,
            Some(vec![
                dec!(50002.12345678901234567890123),
                dec!(50003.12345678901234567890123),
            ])
        );
        assert_eq!(
            ctx.shared.day_base_vlm,
            Some(dec!(12345.12345678901234567890123))
        );
        assert_eq!(ctx.funding, dec!(-0.0000000000000000000000000001));
        assert_eq!(ctx.open_interest, dec!(9007199254740993.01));
        assert_eq!(ctx.oracle_px, dec!(50004.12345678901234567890123));
        assert_eq!(ctx.premium, Some(dec!(0.0000000000000000000000000002)));
    }

    #[rstest]
    #[case(true)]
    #[case(false)]
    fn test_ws_active_asset_ctx_optional_decimals(#[case] explicit_null: bool) {
        let mut json: serde_json::Value = serde_json::from_str(include_str!(
            "../../test_data/ws_active_asset_ctx_decimal.json"
        ))
        .unwrap();
        let ctx = json["data"]["ctx"].as_object_mut().unwrap();

        for field in ["midPx", "impactPxs", "dayBaseVlm", "premium"] {
            if explicit_null {
                ctx.insert(field.to_string(), serde_json::Value::Null);
            } else {
                ctx.remove(field);
            }
        }

        let msg: HyperliquidWsMessage = serde_json::from_value(json).unwrap();

        let HyperliquidWsMessage::ActiveAssetCtx {
            data: WsActiveAssetCtxData::Perp { ctx, .. },
        } = msg
        else {
            panic!("Expected perpetual ActiveAssetCtx message");
        };

        assert_eq!(ctx.shared.mid_px, None);
        assert_eq!(ctx.shared.impact_pxs, None);
        assert_eq!(ctx.shared.day_base_vlm, None);
        assert_eq!(ctx.premium, None);
    }

    #[rstest]
    fn test_ws_active_spot_asset_ctx_preserves_decimals() {
        let json = include_str!("../../test_data/ws_active_spot_asset_ctx_decimal.json");
        let msg: HyperliquidWsMessage = serde_json::from_str(json).unwrap();

        let HyperliquidWsMessage::ActiveSpotAssetCtx {
            data: WsActiveAssetCtxData::Spot { coin, ctx },
        } = msg
        else {
            panic!("Expected spot ActiveAssetCtx message");
        };

        assert_eq!(coin, "@107");
        assert_eq!(ctx.shared.day_ntl_vlm, dec!(1234567890.1234567890123456789));
        assert_eq!(ctx.shared.prev_day_px, dec!(31.12345678901234567890123456));
        assert_eq!(ctx.shared.mark_px, dec!(32.12345678901234567890123456));
        assert_eq!(ctx.shared.mid_px, None);
        assert_eq!(ctx.shared.impact_pxs, None);
        assert_eq!(ctx.shared.day_base_vlm, None);
        assert_eq!(ctx.circulating_supply, dec!(9007199254740993.01));
    }

    #[rstest]
    fn test_signature_data_serialization_and_debug_redaction() {
        let signature = SignatureData {
            r: SecretString::from("0xsignature-r"),
            s: SecretString::from("0xsignature-s"),
            v: SecretString::from("0x1b"),
        };
        let wire = serde_json::to_value(&signature).unwrap();
        let debug = format!("{signature:?}");

        assert_eq!(wire["r"], "0xsignature-r");
        assert_eq!(wire["s"], "0xsignature-s");
        assert_eq!(wire["v"], "0x1b");
        assert_eq!(debug.matches(REDACTED).count(), 3);
        assert!(!debug.contains("0xsignature-r"));
        assert!(!debug.contains("0xsignature-s"));
        assert!(!debug.contains("0x1b"));
    }

    #[rstest]
    fn test_subscription_request_serialization() {
        let sub = SubscriptionRequest::L2Book {
            coin: Ustr::from("BTC"),
            n_sig_figs: Some(5),
            mantissa: None,
        };

        let json = serde_json::to_string(&sub).unwrap();
        assert!(json.contains(r#""type":"l2Book""#));
        assert!(json.contains(r#""coin":"BTC""#));
    }

    #[rstest]
    fn test_hyperliquid_ws_request_serialization() {
        let req = HyperliquidWsRequest::Subscribe {
            subscription: SubscriptionRequest::Trades {
                coin: Ustr::from("ETH"),
            },
        };

        let json = serde_json::to_string(&req).unwrap();
        assert!(json.contains(r#""method":"subscribe""#));
        assert!(json.contains(r#""type":"trades""#));
    }

    #[rstest]
    fn test_order_request_serialization() {
        let order = OrderRequest {
            a: 0,    // BTC asset ID
            b: true, // buy
            p: "50000.0".to_string(),
            s: "0.1".to_string(),
            r: false,
            t: OrderTypeRequest::Limit {
                tif: TimeInForceRequest::Gtc,
            },
            c: Some("client-123".to_string()),
        };

        let json = serde_json::to_string(&order).unwrap();
        assert!(json.contains(r#""a":0"#));
        assert!(json.contains(r#""b":true"#));
        assert!(json.contains(r#""p":"50000.0""#));
    }

    #[rstest]
    fn test_ws_trade_data_deserialization() {
        let json = r#"{
            "coin": "BTC",
            "side": "B",
            "px": "50000.0",
            "sz": "0.1",
            "hash": "0x123",
            "time": 1234567890,
            "tid": 12345,
            "users": ["0xabc", "0xdef"]
        }"#;

        let trade: WsTradeData = serde_json::from_str(json).unwrap();
        assert_eq!(trade.coin, "BTC");
        assert_eq!(trade.side, HyperliquidSide::Buy);
        assert_eq!(trade.px, dec!(50000.0));
    }

    #[rstest]
    fn test_ws_book_data_deserialization() {
        let json = r#"{
            "coin": "ETH",
            "levels": [
                [{"px": "3000.0", "sz": "1.0", "n": 1}],
                [{"px": "3001.0", "sz": "2.0", "n": 2}]
            ],
            "time": 1234567890
        }"#;

        let book: WsBookData = serde_json::from_str(json).unwrap();
        assert_eq!(book.coin, "ETH");
        assert_eq!(book.levels[0].len(), 1);
        assert_eq!(book.levels[1].len(), 1);
    }

    #[rstest]
    fn test_ws_trailing_stop_data_deserialization() {
        let json = r#"{
            "offset": "100.0",
            "offsetType": "price",
            "callbackPrice": "50000.0"
        }"#;

        let data: WsTrailingStopData = serde_json::from_str(json).unwrap();
        assert_eq!(data.offset, dec!(100.0));
        assert_eq!(data.offset_type, TrailingOffsetType::Price);
        assert_eq!(data.callback_price.unwrap(), dec!(50000.0));
    }

    #[rstest]
    fn test_ws_trigger_activated_data_deserialization() {
        let json = r#"{
            "coin": "BTC",
            "oid": 12345,
            "time": 1704470400000,
            "triggerPx": "50000.0",
            "tpsl": "sl"
        }"#;

        let data: WsTriggerActivatedData = serde_json::from_str(json).unwrap();
        assert_eq!(data.coin, Ustr::from("BTC"));
        assert_eq!(data.oid, 12345);
        assert_eq!(data.trigger_px, dec!(50000.0));
        assert_eq!(data.tpsl, HyperliquidTpSl::Sl);
        assert_eq!(data.time, 1_704_470_400_000);
    }

    #[rstest]
    fn test_ws_trigger_triggered_data_deserialization() {
        let json = r#"{
            "coin": "ETH",
            "oid": 67890,
            "time": 1704470500000,
            "triggerPx": "3000.0",
            "marketPx": "3001.0",
            "tpsl": "tp",
            "resultingOid": 99999
        }"#;

        let data: WsTriggerTriggeredData = serde_json::from_str(json).unwrap();
        assert_eq!(data.coin, Ustr::from("ETH"));
        assert_eq!(data.oid, 67890);
        assert_eq!(data.trigger_px, dec!(3000.0));
        assert_eq!(data.market_px, dec!(3001.0));
        assert_eq!(data.tpsl, HyperliquidTpSl::Tp);
        assert_eq!(data.resulting_oid, Some(99999));
    }

    #[rstest]
    fn test_ws_fill_data_deserialization_with_cloid_and_twap() {
        let json = r#"{
            "coin": "@107",
            "px": "31.737",
            "sz": "0.31",
            "side": "B",
            "time": 1769920606068,
            "startPosition": "0.0",
            "dir": "Buy",
            "closedPnl": "0.0",
            "hash": "0xc731e7561e5334a0c8ab043472ce7d01d400ff3bb95653726afa92a8dd570e8b",
            "oid": 308086083674,
            "crossed": true,
            "fee": "0.00021699",
            "tid": 812806034449156,
            "cloid": "0xd211f1c27288259290850338d22132a0",
            "feeToken": "HYPE",
            "twapId": null
        }"#;

        let fill: WsFillData = serde_json::from_str(json).unwrap();
        assert_eq!(fill.coin, "@107");
        assert_eq!(fill.px, dec!(31.737));
        assert_eq!(fill.sz, dec!(0.31));
        assert_eq!(fill.side, HyperliquidSide::Buy);
        assert_eq!(fill.oid, 308_086_083_674);
        assert!(fill.crossed);
        assert_eq!(fill.fee, dec!(0.00021699));
        assert_eq!(fill.fee_token, "HYPE");
        assert_eq!(
            fill.cloid,
            Some("0xd211f1c27288259290850338d22132a0".to_string())
        );
        assert!(fill.twap_id.is_none() || fill.twap_id == Some(serde_json::Value::Null));
    }

    #[rstest]
    fn test_ws_user_fills_message_deserialization() {
        let json = r#"{"channel":"user","data":{"fills":[{"coin":"@107","px":"31.737","sz":"0.31","side":"B","time":1769920606068,"startPosition":"0.0","dir":"Buy","closedPnl":"0.0","hash":"0xc731e7561e5334a0c8ab043472ce7d01d400ff3bb95653726afa92a8dd570e8b","oid":308086083674,"crossed":true,"fee":"0.00021699","tid":812806034449156,"cloid":"0xd211f1c27288259290850338d22132a0","feeToken":"HYPE","twapId":null}]}}"#;

        let msg: HyperliquidWsMessage = serde_json::from_str(json).unwrap();

        match msg {
            HyperliquidWsMessage::User { data } => match data {
                WsUserEventData::Fills { fills } => {
                    assert_eq!(fills.len(), 1);
                    let fill = &fills[0];
                    assert_eq!(fill.coin, "@107");
                    assert_eq!(fill.px, dec!(31.737));
                    assert_eq!(
                        fill.cloid,
                        Some("0xd211f1c27288259290850338d22132a0".to_string())
                    );
                }
                _ => panic!("Expected Fills variant"),
            },
            _ => panic!("Expected User channel message"),
        }
    }

    #[rstest]
    fn test_ws_user_fills_message_with_builder_fee() {
        // Real message from production that was failing
        let json = r#"{"channel":"user","data":{"fills":[{"coin":"BTC","px":"79146.0","sz":"0.001","side":"A","time":1769940855551,"startPosition":"0.00093","dir":"Long > Short","closedPnl":"0.046128","hash":"0x5f8b9c337a197c4061050434769793020e020019151c9b1203544786391d562b","oid":308254271324,"crossed":false,"fee":"0.019785","builderFee":"0.007914","tid":404237815023429,"cloid":"0x50663504b0f4fedea00080176229d94f","feeToken":"USDC","twapId":null}]}}"#;

        let msg: HyperliquidWsMessage = serde_json::from_str(json).unwrap();

        match msg {
            HyperliquidWsMessage::User { data } => match data {
                WsUserEventData::Fills { fills } => {
                    assert_eq!(fills.len(), 1);
                    let fill = &fills[0];
                    assert_eq!(fill.coin, "BTC");
                    assert_eq!(fill.px, dec!(79146.0));
                    assert_eq!(fill.side, HyperliquidSide::Sell);
                    assert_eq!(fill.builder_fee, Some(dec!(0.007914)));
                    assert_eq!(fill.fee_token, "USDC");
                }
                _ => panic!("Expected Fills variant"),
            },
            _ => panic!("Expected User channel message"),
        }
    }

    #[rstest]
    fn test_ws_user_fills_message_with_liquidation() {
        // Real message from production that failed to parse: the liquidation
        // block carries `markPx` as a quoted string like every other decimal.
        let json = include_str!("../../test_data/ws_user_fill_liquidation.json");

        let msg: HyperliquidWsMessage = serde_json::from_str(json).unwrap();

        match msg {
            HyperliquidWsMessage::User { data } => match data {
                WsUserEventData::Fills { fills } => {
                    assert_eq!(fills.len(), 1);
                    let fill = &fills[0];
                    let liquidation = fill.liquidation.as_ref().expect("expected liquidation");
                    assert_eq!(fill.coin, "BTC");
                    assert_eq!(fill.side, HyperliquidSide::Sell);
                    assert_eq!(liquidation.mark_px, dec!(66607.0));
                    assert_eq!(liquidation.method, HyperliquidLiquidationMethod::Market);
                    assert_eq!(
                        liquidation.liquidated_user.as_deref(),
                        Some("0x360878d351f05975e25f1807a27895e1e5e004fb"),
                    );
                }
                _ => panic!("Expected Fills variant"),
            },
            _ => panic!("Expected User channel message"),
        }
    }

    #[rstest]
    fn test_ws_trade_data_round_trips_decimals_as_strings() {
        // Deserializing into Decimal then serializing must reproduce the
        // string wire form (with scale preserved), not emit a JSON number.
        let json = r#"{"coin":"BTC","side":"B","px":"66653.0","sz":"0.001","hash":"0xabc","time":1,"tid":2,"users":["0xa","0xb"]}"#;

        let trade: WsTradeData = serde_json::from_str(json).unwrap();
        assert_eq!(trade.px, dec!(66653.0));
        assert_eq!(trade.sz, dec!(0.001));

        let value = serde_json::to_value(&trade).unwrap();
        assert_eq!(value["px"], serde_json::Value::from("66653.0"));
        assert_eq!(value["sz"], serde_json::Value::from("0.001"));
    }
}
