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

//! Wire frames and handler-output message types for Lighter streams.

use ahash::AHashMap;
#[cfg(test)]
use nautilus_core::string::secret::REDACTED;
use nautilus_core::{
    serialization::{
        deserialize_decimal, deserialize_decimal_from_str, deserialize_decimal_native,
        deserialize_decimal_or_zero, deserialize_optional_decimal,
        deserialize_optional_decimal_from_str,
    },
    string::secret::SecretString,
};
use nautilus_model::{
    data::{
        Bar, FundingRateUpdate, IndexPriceUpdate, MarkPriceUpdate, OrderBookDeltas, OrderBookDepth,
        QuoteTick, TradeTick,
    },
    events::AccountState,
    reports::PositionStatusReport,
};
use rust_decimal::Decimal;
use serde::{
    Deserialize, Serialize,
    de::{self, IgnoredAny, MapAccess, SeqAccess, Visitor},
};
use serde_json::value::RawValue;
use ustr::Ustr;
use zeroize::Zeroize;

use crate::{
    common::enums::{LighterCandleResolution, LighterTxStatus},
    http::models::{
        LighterBinaryOptionMarketStats, LighterBinaryOptionPosition, LighterBinaryOptionPositions,
        LighterOrder, LighterPriceLevel, LighterTrade, deserialize_tx_metadata,
    },
};

pub(crate) const TX_BATCH_ID_PREFIX: &str = "tx-batch:";

/// Request ID prefix of a single `jsonapi/sendtx`, followed by the signed transaction hash.
pub(crate) const TX_ID_PREFIX: &str = "tx:";

/// Inbound message produced by the Lighter feed handler and consumed by the
/// data and execution clients.
///
/// Account-stream variants carry typed Nautilus reports so that the execution
/// client can route them without re-parsing. Fills can arrive on both
/// `account_orders` (as the embedded fill quantity) and `account_all_trades`
/// (as discrete trade prints); the handler emits both untouched and the
/// execution-side consumer is responsible for cross-source dedup.
#[derive(Clone, Debug)]
pub enum NautilusWsMessage {
    Trades(Vec<TradeTick>),
    Quote(QuoteTick),
    Deltas(OrderBookDeltas),
    Depth(Box<OrderBookDepth>),
    Bar(Bar),
    MarkPrice(MarkPriceUpdate),
    IndexPrice(IndexPriceUpdate),
    FundingRate(FundingRateUpdate),
    BinaryOptionMarketStats {
        stats: Box<LighterBinaryOptionMarketStats>,
        timestamp_ms: u64,
    },
    BinaryOptionMarketStatsSubscriptionFailed {
        market_id: i64,
    },
    ExecutionReports(Vec<ExecutionReport>),
    AccountOrdersSnapshot(Vec<LighterOrder>),
    PositionSnapshot {
        reports: Vec<PositionStatusReport>,
        skipped_market_ids: Vec<i64>,
    },
    PositionUpdate {
        reports: Vec<PositionStatusReport>,
        closed_market_ids: Vec<i64>,
        skipped_market_ids: Vec<i64>,
    },
    BinaryOptionPositionSnapshot {
        reports: Vec<PositionStatusReport>,
        positions: Vec<LighterBinaryOptionPosition>,
        closed_market_ids: Vec<i64>,
        skipped_market_ids: Vec<i64>,
    },
    BinaryOptionPositionUpdate {
        reports: Vec<PositionStatusReport>,
        positions: Vec<LighterBinaryOptionPosition>,
        closed_market_ids: Vec<i64>,
        skipped_market_ids: Vec<i64>,
    },
    BinaryOptionPositionMalformed {
        is_snapshot: bool,
    },
    AccountState(Box<AccountState>),
    SendTxAck {
        connection_epoch: u64,
        tx_hash: Option<String>,
        code: i64,
        metadata: SendTxResponseMetadata,
    },
    SendTxRejected {
        connection_epoch: u64,
        source: SendTxRejectionSource,
        code: Option<i64>,
        message: String,
        tx_hash: Option<String>,
    },
    SendTxBatchResult {
        connection_epoch: u64,
        id: String,
        code: i64,
        message: String,
        tx_hashes: Vec<String>,
        metadata: SendTxResponseMetadata,
    },
    AccountTx {
        connection_epoch: u64,
        txs: Vec<LighterWsTx>,
    },
    Raw(serde_json::Value),
    Reconnected {
        connection_epoch: u64,
    },
    /// Marker emitted by the feed handler right after each account stream
    /// has delivered its first frame. The execution consumption loop forwards
    /// any preceding typed reports first, then marks the corresponding
    /// readiness flag, keeping `connect()` blocked until applied state is
    /// observable to strategies.
    AccountStreamFirstFrame(AccountStream),
}

impl NautilusWsMessage {
    #[must_use]
    pub(crate) fn with_connection_epoch(mut self, connection_epoch: u64) -> Self {
        match &mut self {
            Self::AccountTx {
                connection_epoch: epoch,
                ..
            }
            | Self::SendTxAck {
                connection_epoch: epoch,
                ..
            }
            | Self::SendTxRejected {
                connection_epoch: epoch,
                ..
            }
            | Self::SendTxBatchResult {
                connection_epoch: epoch,
                ..
            } => *epoch = connection_epoch,
            _ => {}
        }

        self
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SendTxResponseMetadata {
    pub predicted_execution_time_ms: Option<i64>,
    pub volume_quota_remaining: Option<i64>,
    pub remaining_send_tx: Option<i64>,
}

impl SendTxResponseMetadata {
    pub(super) fn from_json(value: &serde_json::Value) -> Self {
        Self {
            predicted_execution_time_ms: value["predicted_execution_time_ms"].as_i64(),
            volume_quota_remaining: value["volume_quota_remaining"].as_i64(),
            remaining_send_tx: value["remaining_send_tx"].as_i64(),
        }
    }
}

/// Account snapshot stream used to establish execution readiness.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AccountStream {
    Orders,
    Trades,
    Positions,
    Assets,
    UserStats,
}

/// Origin of a Lighter `sendTx` rejection signal.
///
/// `Ack` is a direct non-200 response to our own `jsonapi/sendtx` request,
/// attributable via the transaction hash it echoes, as `tx_hash` or in our
/// request ID, when present and the FIFO head otherwise. `BareError` is a
/// standalone error frame that carries no correlation field, so attribution
/// relies on the FIFO pending queue plus a short attribution window; only
/// codes in the venue's transaction range are routed here at all.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SendTxRejectionSource {
    Ack,
    BareError,
}

/// Wrapper for the raw venue payloads emitted on Lighter account streams.
///
/// Carries unparsed [`LighterOrder`] / [`LighterTrade`] so the execution
/// consumption loop can decide between two paths:
///
/// - Tracked: build a typed `OrderEventAny` variant via the parsers in
///   [`crate::websocket::parse`].
/// - Untracked: convert to `OrderStatusReport` / `FillReport` and forward
///   for the engine's external-order reconciliation pipeline.
///
/// The handler produces these in batches per frame so that all reports
/// observed in one venue update are delivered atomically to the consumer.
#[derive(Clone, Debug)]
#[allow(
    clippy::large_enum_variant,
    reason = "payload variants are short-lived and consumed once on the venue-message channel"
)]
pub enum ExecutionReport {
    Order(LighterOrder),
    Fill(LighterTrade),
    Settlement(LighterTrade),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum LighterWsRequest {
    #[serde(rename = "subscribe")]
    Subscribe {
        channel: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        auth: Option<SecretString>,
    },
    #[serde(rename = "unsubscribe")]
    Unsubscribe { channel: String },
    #[serde(rename = "jsonapi/sendtx")]
    SendTx { data: LighterWsSendTx },
    #[serde(rename = "jsonapi/sendtxbatch")]
    SendTxBatch { data: LighterWsSendTxBatch },
}

impl Zeroize for LighterWsRequest {
    fn zeroize(&mut self) {
        if let Self::Subscribe { auth, .. } = self {
            auth.zeroize();
        }
    }
}

impl LighterWsRequest {
    #[must_use]
    pub fn subscribe(channel: impl Into<String>) -> Self {
        Self::Subscribe {
            channel: channel.into(),
            auth: None,
        }
    }

    #[must_use]
    pub fn subscribe_auth(channel: impl Into<String>, auth: impl Into<SecretString>) -> Self {
        Self::Subscribe {
            channel: channel.into(),
            auth: Some(auth.into()),
        }
    }

    #[must_use]
    pub fn unsubscribe(channel: impl Into<String>) -> Self {
        Self::Unsubscribe {
            channel: channel.into(),
        }
    }
}

/// `tx_info` is carried as [`Box<RawValue>`] so the typed-tx renderer in
/// [`crate::signing::tx::TxInfoJson`] can hand the wrapper a pre-rendered
/// JSON string without paying for a parse-into-Value round-trip on every
/// exec command. The outer [`LighterWsRequest`] serialization emits the raw
/// source bytes inline. `PartialEq` is not derived because [`RawValue`]
/// doesn't implement it.
///
/// `id` correlates the response: the venue echoes it in acknowledgements and
/// rejections alike.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LighterWsSendTx {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub tx_type: u8,
    pub tx_info: Box<RawValue>,
}

/// WebSocket batch payload with JSON-encoded transaction arrays.
///
/// `tx_types` encodes transaction type numbers; `tx_infos` encodes signed
/// transaction JSON strings. Their positions correspond within the batch.
/// `id` correlates the response. The venue permits at most 15 transactions.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LighterWsSendTxBatch {
    pub id: String,
    pub tx_types: String,
    pub tx_infos: String,
}

/// Wire labels for the Lighter WebSocket channel taxonomy.
///
/// Centralizes the channel name strings (`"order_book"`, `"trade"`, ...) so
/// outbound subscription payloads, topic keys, and inbound topic parsing all
/// share one source of truth.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LighterWsChannelKind {
    OrderBook,
    Ticker,
    Trade,
    Candle,
    MarketStats,
    SpotMarketStats,
    BinaryOptionMarketStats,
    AccountAll,
    AccountOrders,
    AccountAllOrders,
    AccountAllTrades,
    AccountAllPositions,
    AccountAllAssets,
    AccountTx,
    UserStats,
    Height,
}

impl LighterWsChannelKind {
    /// Returns the venue wire label for this channel kind.
    #[must_use]
    pub const fn as_wire_str(self) -> &'static str {
        match self {
            Self::OrderBook => "order_book",
            Self::Ticker => "ticker",
            Self::Trade => "trade",
            Self::Candle => "candle",
            Self::MarketStats => "market_stats",
            Self::SpotMarketStats => "spot_market_stats",
            Self::BinaryOptionMarketStats => "bo_market_stats",
            Self::AccountAll => "account_all",
            Self::AccountOrders => "account_orders",
            Self::AccountAllOrders => "account_all_orders",
            Self::AccountAllTrades => "account_all_trades",
            Self::AccountAllPositions => "account_all_positions",
            Self::AccountAllAssets => "account_all_assets",
            Self::AccountTx => "account_tx",
            Self::UserStats => "user_stats",
            Self::Height => "height",
        }
    }

    /// Returns the channel kind matching `wire_str`, or `None` if unknown.
    #[must_use]
    pub fn from_wire_str(wire_str: &str) -> Option<Self> {
        match wire_str {
            "order_book" => Some(Self::OrderBook),
            "ticker" => Some(Self::Ticker),
            "trade" => Some(Self::Trade),
            "candle" => Some(Self::Candle),
            "market_stats" => Some(Self::MarketStats),
            "spot_market_stats" => Some(Self::SpotMarketStats),
            "bo_market_stats" => Some(Self::BinaryOptionMarketStats),
            "account_all" => Some(Self::AccountAll),
            "account_orders" => Some(Self::AccountOrders),
            "account_all_orders" => Some(Self::AccountAllOrders),
            "account_all_trades" => Some(Self::AccountAllTrades),
            "account_all_positions" => Some(Self::AccountAllPositions),
            "account_all_assets" => Some(Self::AccountAllAssets),
            "account_tx" => Some(Self::AccountTx),
            "user_stats" => Some(Self::UserStats),
            "height" => Some(Self::Height),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LighterWsChannel {
    OrderBook(i64),
    Ticker(i64),
    MarketStats(LighterMarketSelection),
    SpotMarketStats(LighterMarketSelection),
    BinaryOptionMarketStats(LighterMarketSelection),
    Trade(i64),
    Candle {
        market_index: i64,
        resolution: LighterCandleResolution,
    },
    AccountAll(i64),
    AccountOrders {
        market_index: i64,
        account_index: i64,
    },
    AccountAllOrders(i64),
    AccountAllTrades(i64),
    AccountAllPositions(i64),
    AccountAllAssets(i64),
    AccountTx(i64),
    UserStats(i64),
    Height,
}

impl LighterWsChannel {
    /// Returns the kind of this channel.
    #[must_use]
    pub const fn kind(&self) -> LighterWsChannelKind {
        match self {
            Self::OrderBook(_) => LighterWsChannelKind::OrderBook,
            Self::Ticker(_) => LighterWsChannelKind::Ticker,
            Self::Trade(_) => LighterWsChannelKind::Trade,
            Self::Candle { .. } => LighterWsChannelKind::Candle,
            Self::MarketStats(_) => LighterWsChannelKind::MarketStats,
            Self::SpotMarketStats(_) => LighterWsChannelKind::SpotMarketStats,
            Self::BinaryOptionMarketStats(_) => LighterWsChannelKind::BinaryOptionMarketStats,
            Self::AccountAll(_) => LighterWsChannelKind::AccountAll,
            Self::AccountOrders { .. } => LighterWsChannelKind::AccountOrders,
            Self::AccountAllOrders(_) => LighterWsChannelKind::AccountAllOrders,
            Self::AccountAllTrades(_) => LighterWsChannelKind::AccountAllTrades,
            Self::AccountAllPositions(_) => LighterWsChannelKind::AccountAllPositions,
            Self::AccountAllAssets(_) => LighterWsChannelKind::AccountAllAssets,
            Self::AccountTx(_) => LighterWsChannelKind::AccountTx,
            Self::UserStats(_) => LighterWsChannelKind::UserStats,
            Self::Height => LighterWsChannelKind::Height,
        }
    }

    #[must_use]
    pub fn subscription_channel(&self) -> String {
        let kind = self.kind().as_wire_str();

        match self {
            Self::OrderBook(market_index)
            | Self::Ticker(market_index)
            | Self::Trade(market_index) => format!("{kind}/{market_index}"),
            Self::Candle {
                market_index,
                resolution,
            } => format!("{kind}/{market_index}/{}", resolution.as_str()),
            Self::MarketStats(selection)
            | Self::SpotMarketStats(selection)
            | Self::BinaryOptionMarketStats(selection) => {
                format!("{kind}/{}", selection.subscription_value())
            }
            Self::AccountAll(account_index)
            | Self::AccountAllOrders(account_index)
            | Self::AccountAllTrades(account_index)
            | Self::AccountAllPositions(account_index)
            | Self::AccountAllAssets(account_index)
            | Self::AccountTx(account_index)
            | Self::UserStats(account_index) => format!("{kind}/{account_index}"),
            Self::AccountOrders {
                market_index,
                account_index,
            } => format!("{kind}/{market_index}/{account_index}"),
            Self::Height => kind.to_string(),
        }
    }

    /// Returns the canonical topic key used to track this subscription.
    ///
    /// Lighter inbound frames carry a `channel` field formatted with `:`
    /// (e.g. `order_book:0`) while outbound subscribe payloads use `/`
    /// (e.g. `order_book/0`). The topic key matches the inbound form so the
    /// handler can correlate frame channel fields against the tracked
    /// subscription set.
    #[must_use]
    pub fn topic_key(&self) -> String {
        self.subscription_channel().replace('/', ":")
    }

    /// Returns `true` when subscribing to this channel requires an auth token.
    #[must_use]
    pub const fn requires_auth(&self) -> bool {
        matches!(
            self,
            Self::AccountAll(_)
                | Self::AccountOrders { .. }
                | Self::AccountAllOrders(_)
                | Self::AccountAllTrades(_)
                | Self::AccountAllPositions(_)
                | Self::AccountAllAssets(_)
                | Self::AccountTx(_)
                | Self::UserStats(_)
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LighterMarketSelection {
    All,
    Market(i64),
}

impl LighterMarketSelection {
    fn subscription_value(self) -> String {
        match self {
            Self::All => "all".to_string(),
            Self::Market(market_index) => market_index.to_string(),
        }
    }
}

/// Transaction status update published by the authenticated `account_tx` stream.
///
/// `queued_at` and `executed_at` use milliseconds. `transaction_time` uses microseconds.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LighterWsTx {
    pub hash: String,
    pub status: LighterTxStatus,
    pub event_info: String,
    #[serde(
        rename = "type",
        default,
        deserialize_with = "deserialize_tx_number",
        skip_serializing_if = "Option::is_none"
    )]
    pub tx_type: Option<u8>,
    #[serde(
        default,
        deserialize_with = "deserialize_tx_number",
        skip_serializing_if = "Option::is_none"
    )]
    pub account_index: Option<i64>,
    #[serde(
        default,
        deserialize_with = "deserialize_tx_number",
        skip_serializing_if = "Option::is_none"
    )]
    pub api_key_index: Option<u8>,
    #[serde(
        default,
        deserialize_with = "deserialize_tx_number",
        skip_serializing_if = "Option::is_none"
    )]
    pub nonce: Option<i64>,
    #[serde(
        default,
        deserialize_with = "deserialize_tx_metadata",
        skip_serializing_if = "Option::is_none"
    )]
    pub info: Option<SecretString>,
    #[serde(
        default,
        deserialize_with = "deserialize_tx_metadata",
        skip_serializing_if = "Option::is_none"
    )]
    pub transaction_index: Option<i64>,
    #[serde(
        default,
        deserialize_with = "deserialize_tx_metadata",
        skip_serializing_if = "Option::is_none"
    )]
    pub l1_address: Option<String>,
    #[serde(
        default,
        deserialize_with = "deserialize_tx_metadata",
        skip_serializing_if = "Option::is_none"
    )]
    pub expire_at: Option<i64>,
    #[serde(
        default,
        deserialize_with = "deserialize_tx_metadata",
        skip_serializing_if = "Option::is_none"
    )]
    pub block_height: Option<i64>,
    #[serde(
        default,
        deserialize_with = "deserialize_tx_metadata",
        skip_serializing_if = "Option::is_none"
    )]
    pub queued_at: Option<i64>,
    #[serde(
        default,
        deserialize_with = "deserialize_tx_metadata",
        skip_serializing_if = "Option::is_none"
    )]
    pub executed_at: Option<i64>,
    #[serde(
        default,
        deserialize_with = "deserialize_tx_metadata",
        skip_serializing_if = "Option::is_none"
    )]
    pub sequence_index: Option<i64>,
    #[serde(
        default,
        deserialize_with = "deserialize_tx_metadata",
        skip_serializing_if = "Option::is_none"
    )]
    pub parent_hash: Option<String>,
    #[serde(
        default,
        deserialize_with = "deserialize_tx_metadata",
        skip_serializing_if = "Option::is_none"
    )]
    pub transaction_time: Option<i64>,
}

fn deserialize_tx_number<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: TryFrom<i64>,
{
    Ok(serde_json::Value::deserialize(deserializer)?
        .as_i64()
        .and_then(|value| T::try_from(value).ok()))
}

/// A venue WebSocket data or account frame.
///
/// Account `transaction_time` fields preserve raw microseconds, including zero.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum LighterWsFrame {
    #[serde(rename = "shutdown")]
    Shutdown { close_in_ms: u64 },
    #[serde(rename = "subscribed/order_book")]
    OrderBookSnapshot {
        channel: Ustr,
        #[serde(default)]
        last_updated_at: u64,
        offset: i64,
        order_book: LighterWsOrderBook,
        timestamp: u64,
    },
    #[serde(rename = "update/order_book")]
    OrderBook {
        channel: Ustr,
        last_updated_at: u64,
        offset: i64,
        order_book: LighterWsOrderBook,
        timestamp: u64,
    },
    #[serde(rename = "subscribed/ticker")]
    TickerSnapshot {
        channel: Ustr,
        #[serde(default)]
        last_updated_at: u64,
        nonce: i64,
        ticker: LighterTicker,
        timestamp: u64,
    },
    #[serde(rename = "update/ticker")]
    Ticker {
        channel: Ustr,
        last_updated_at: u64,
        nonce: i64,
        ticker: LighterTicker,
        timestamp: u64,
    },
    #[serde(rename = "update/market_stats", alias = "subscribed/market_stats")]
    MarketStats {
        channel: Ustr,
        market_stats: LighterMarketStatsPayload,
        timestamp: u64,
    },
    #[serde(
        rename = "update/spot_market_stats",
        alias = "subscribed/spot_market_stats"
    )]
    SpotMarketStats {
        channel: Ustr,
        spot_market_stats: LighterSpotMarketStatsPayload,
        timestamp: u64,
    },
    #[serde(rename = "subscribed/trade")]
    TradeSnapshot {
        channel: Ustr,
        #[serde(default, deserialize_with = "deserialize_trade_vec")]
        liquidation_trades: Vec<LighterTrade>,
        nonce: i64,
        #[serde(default, deserialize_with = "deserialize_trade_vec")]
        trades: Vec<LighterTrade>,
    },
    #[serde(rename = "update/trade")]
    Trade {
        channel: Ustr,
        #[serde(default, deserialize_with = "deserialize_trade_vec")]
        liquidation_trades: Vec<LighterTrade>,
        nonce: i64,
        #[serde(default, deserialize_with = "deserialize_trade_vec")]
        trades: Vec<LighterTrade>,
    },
    #[serde(rename = "update/account_orders", alias = "subscribed/account_orders")]
    AccountOrders {
        account: i64,
        channel: Ustr,
        nonce: i64,
        orders: AHashMap<Ustr, Vec<LighterOrder>>,
    },
    #[serde(rename = "subscribed/account_all_orders")]
    AccountAllOrdersSnapshot {
        channel: Ustr,
        orders: AHashMap<Ustr, Vec<LighterOrder>>,
    },
    #[serde(rename = "update/account_all_orders")]
    AccountAllOrders {
        channel: Ustr,
        orders: AHashMap<Ustr, Vec<LighterOrder>>,
    },
    #[serde(rename = "subscribed/account_tx")]
    AccountTxSubscribed { channel: Ustr },
    #[serde(rename = "update/account_tx")]
    AccountTx {
        channel: Ustr,
        txs: Vec<LighterWsTx>,
    },
    #[serde(rename = "subscribed/account_all_trades")]
    AccountAllTradesSnapshot {
        channel: Ustr,
        #[serde(default, deserialize_with = "deserialize_trade_vec")]
        trades: Vec<LighterTrade>,
        #[serde(deserialize_with = "deserialize_decimal")]
        total_volume: Decimal,
        #[serde(deserialize_with = "deserialize_decimal")]
        monthly_volume: Decimal,
        #[serde(deserialize_with = "deserialize_decimal")]
        weekly_volume: Decimal,
        #[serde(deserialize_with = "deserialize_decimal")]
        daily_volume: Decimal,
    },
    #[serde(rename = "update/account_all_trades")]
    AccountAllTrades {
        channel: Ustr,
        trades: AHashMap<Ustr, Vec<LighterTrade>>,
    },
    #[serde(rename = "subscribed/account_all")]
    AccountAllSnapshot {
        channel: Ustr,
        #[serde(
            default,
            deserialize_with = "LighterBinaryOptionPositions::deserialize_present",
            skip_serializing_if = "Option::is_none"
        )]
        bo_positions:
            Option<LighterBinaryOptionPositions<AHashMap<Ustr, LighterBinaryOptionPosition>>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        transaction_time: Option<i64>,
    },
    #[serde(rename = "update/account_all")]
    AccountAll {
        channel: Ustr,
        #[serde(
            default,
            deserialize_with = "LighterBinaryOptionPositions::deserialize_present",
            skip_serializing_if = "Option::is_none"
        )]
        bo_positions:
            Option<LighterBinaryOptionPositions<AHashMap<Ustr, LighterBinaryOptionPosition>>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        transaction_time: Option<i64>,
    },
    #[serde(rename = "subscribed/account_market")]
    AccountMarketSnapshot {
        channel: Ustr,
        #[serde(
            default,
            deserialize_with = "LighterBinaryOptionPositions::deserialize_present",
            skip_serializing_if = "Option::is_none"
        )]
        bo_position: Option<LighterBinaryOptionPositions<Option<LighterBinaryOptionPosition>>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        transaction_time: Option<i64>,
    },
    #[serde(rename = "update/account_market")]
    AccountMarket {
        channel: Ustr,
        #[serde(
            default,
            deserialize_with = "LighterBinaryOptionPositions::deserialize_present",
            skip_serializing_if = "Option::is_none"
        )]
        bo_position: Option<LighterBinaryOptionPositions<Option<LighterBinaryOptionPosition>>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        transaction_time: Option<i64>,
    },
    #[serde(rename = "subscribed/account_all_positions")]
    AccountAllPositionsSnapshot {
        channel: Ustr,
        positions: AHashMap<Ustr, LighterPosition>,
        #[serde(
            default,
            deserialize_with = "LighterBinaryOptionPositions::deserialize_present",
            skip_serializing_if = "Option::is_none"
        )]
        bo_positions:
            Option<LighterBinaryOptionPositions<AHashMap<Ustr, LighterBinaryOptionPosition>>>,
        #[serde(default)]
        shares: Vec<LighterPoolShares>,
        #[serde(default, deserialize_with = "deserialize_optional_decimal_map")]
        last_funding_round: Option<AHashMap<Ustr, Decimal>>,
        #[serde(default, deserialize_with = "deserialize_optional_decimal_map")]
        last_funding_discount: Option<AHashMap<Ustr, Decimal>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        transaction_time: Option<i64>,
    },
    #[serde(rename = "update/account_all_positions")]
    AccountAllPositions {
        channel: Ustr,
        positions: AHashMap<Ustr, LighterPosition>,
        #[serde(
            default,
            deserialize_with = "LighterBinaryOptionPositions::deserialize_present",
            skip_serializing_if = "Option::is_none"
        )]
        bo_positions:
            Option<LighterBinaryOptionPositions<AHashMap<Ustr, LighterBinaryOptionPosition>>>,
        #[serde(default)]
        shares: Vec<LighterPoolShares>,
        #[serde(default, deserialize_with = "deserialize_optional_decimal_map")]
        last_funding_round: Option<AHashMap<Ustr, Decimal>>,
        #[serde(default, deserialize_with = "deserialize_optional_decimal_map")]
        last_funding_discount: Option<AHashMap<Ustr, Decimal>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        transaction_time: Option<i64>,
    },
    #[serde(
        rename = "update/account_all_assets",
        alias = "subscribed/account_all_assets"
    )]
    AccountAllAssets {
        assets: AHashMap<Ustr, LighterAsset>,
        channel: Ustr,
        timestamp: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        transaction_time: Option<i64>,
    },
    #[serde(rename = "update/user_stats", alias = "subscribed/user_stats")]
    UserStats {
        channel: Ustr,
        stats: LighterUserStats,
        timestamp: u64,
    },
    #[serde(rename = "update/height", alias = "subscribed/height")]
    Height {
        channel: Ustr,
        height: i64,
        timestamp: u64,
    },
    #[serde(rename = "subscribed/candle")]
    CandleSnapshot {
        channel: Ustr,
        candles: Vec<LighterWsCandle>,
        timestamp: u64,
    },
    #[serde(rename = "update/candle")]
    Candle {
        channel: Ustr,
        candles: Vec<LighterWsCandle>,
        timestamp: u64,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LighterWsCandle {
    pub t: i64,
    #[serde(deserialize_with = "deserialize_decimal")]
    pub o: Decimal,
    #[serde(deserialize_with = "deserialize_decimal")]
    pub h: Decimal,
    #[serde(deserialize_with = "deserialize_decimal")]
    pub l: Decimal,
    #[serde(deserialize_with = "deserialize_decimal")]
    pub c: Decimal,
    #[serde(deserialize_with = "deserialize_decimal")]
    pub v: Decimal,
    #[serde(default, rename = "V", deserialize_with = "deserialize_decimal")]
    pub quote_volume: Decimal,
    #[serde(default)]
    pub i: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LighterWsOrderBook {
    pub code: i32,
    pub asks: Vec<LighterPriceLevel>,
    pub bids: Vec<LighterPriceLevel>,
    pub offset: i64,
    pub nonce: i64,
    pub last_updated_at: u64,
    pub begin_nonce: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LighterTicker {
    pub s: Ustr,
    pub a: LighterPriceLevel,
    pub b: LighterPriceLevel,
    pub last_updated_at: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum LighterMarketStatsPayload {
    All(AHashMap<Ustr, LighterMarketStats>),
    One(Box<LighterMarketStats>),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LighterMarketStats {
    pub symbol: Ustr,
    pub market_id: i64,
    #[serde(deserialize_with = "deserialize_decimal_from_str")]
    pub index_price: Decimal,
    #[serde(deserialize_with = "deserialize_decimal_from_str")]
    pub mark_price: Decimal,
    #[serde(deserialize_with = "deserialize_decimal_or_zero")]
    pub mid_price: Decimal,
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_from_str",
        skip_serializing_if = "Option::is_none"
    )]
    pub best_ask_price: Option<Decimal>,
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_from_str",
        skip_serializing_if = "Option::is_none"
    )]
    pub best_bid_price: Option<Decimal>,
    #[serde(deserialize_with = "deserialize_decimal_from_str")]
    pub open_interest: Decimal,
    #[serde(deserialize_with = "deserialize_decimal_from_str")]
    pub open_interest_limit: Decimal,
    #[serde(deserialize_with = "deserialize_decimal_from_str")]
    pub funding_clamp_small: Decimal,
    #[serde(deserialize_with = "deserialize_decimal_from_str")]
    pub funding_clamp_big: Decimal,
    #[serde(deserialize_with = "deserialize_decimal_from_str")]
    pub last_trade_price: Decimal,
    #[serde(deserialize_with = "deserialize_decimal_from_str")]
    pub current_funding_rate: Decimal,
    #[serde(deserialize_with = "deserialize_decimal_from_str")]
    pub funding_rate: Decimal,
    pub funding_timestamp: u64,
    #[serde(deserialize_with = "deserialize_decimal")]
    pub daily_base_token_volume: Decimal,
    #[serde(deserialize_with = "deserialize_decimal")]
    pub daily_quote_token_volume: Decimal,
    #[serde(deserialize_with = "deserialize_decimal")]
    pub daily_price_low: Decimal,
    #[serde(deserialize_with = "deserialize_decimal")]
    pub daily_price_high: Decimal,
    #[serde(deserialize_with = "deserialize_decimal")]
    pub daily_price_change: Decimal,
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_from_str",
        skip_serializing_if = "Option::is_none"
    )]
    pub base_interest_rate: Option<Decimal>,
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_from_str",
        skip_serializing_if = "Option::is_none"
    )]
    pub premium: Option<Decimal>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum LighterSpotMarketStatsPayload {
    All(AHashMap<Ustr, LighterSpotMarketStats>),
    One(Box<LighterSpotMarketStats>),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LighterSpotMarketStats {
    pub symbol: Ustr,
    pub market_id: i64,
    #[serde(deserialize_with = "deserialize_decimal_from_str")]
    pub index_price: Decimal,
    #[serde(deserialize_with = "deserialize_decimal_or_zero")]
    pub mid_price: Decimal,
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_from_str",
        skip_serializing_if = "Option::is_none"
    )]
    pub best_ask_price: Option<Decimal>,
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_from_str",
        skip_serializing_if = "Option::is_none"
    )]
    pub best_bid_price: Option<Decimal>,
    #[serde(deserialize_with = "deserialize_decimal_from_str")]
    pub last_trade_price: Decimal,
    #[serde(deserialize_with = "deserialize_decimal")]
    pub daily_base_token_volume: Decimal,
    #[serde(deserialize_with = "deserialize_decimal")]
    pub daily_quote_token_volume: Decimal,
    #[serde(deserialize_with = "deserialize_decimal")]
    pub daily_price_low: Decimal,
    #[serde(deserialize_with = "deserialize_decimal")]
    pub daily_price_high: Decimal,
    #[serde(deserialize_with = "deserialize_decimal")]
    pub daily_price_change: Decimal,
}

/// A snapshot or update from a Lighter Core `bo_market_stats` subscription.
///
/// Decode directly from JSON to retain the source digits in numeric statistics.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LighterBinaryOptionMarketStatsFrame {
    #[serde(rename = "type")]
    pub kind: LighterBinaryOptionMarketStatsFrameKind,
    pub channel: Ustr,
    pub bo_market_stats: LighterBinaryOptionMarketStatsPayload,
    pub timestamp: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum LighterBinaryOptionMarketStatsFrameKind {
    #[serde(rename = "subscribed/bo_market_stats")]
    Snapshot,
    #[serde(rename = "update/bo_market_stats")]
    Update,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(untagged)]
pub enum LighterBinaryOptionMarketStatsPayload {
    All(AHashMap<Ustr, LighterBinaryOptionMarketStats>),
    One(Box<LighterBinaryOptionMarketStats>),
}

impl<'de> Deserialize<'de> for LighterBinaryOptionMarketStatsPayload {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = Box::<RawValue>::deserialize(deserializer)?;
        if let Ok(all) = serde_json::from_str(raw.get()) {
            return Ok(Self::All(all));
        }

        serde_json::from_str(raw.get())
            .map(Self::One)
            .map_err(de::Error::custom)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LighterPosition {
    pub market_id: i64,
    pub symbol: Ustr,
    #[serde(deserialize_with = "deserialize_decimal_from_str")]
    pub initial_margin_fraction: Decimal,
    pub open_order_count: i64,
    pub pending_order_count: i64,
    pub position_tied_order_count: i64,
    pub sign: i8,
    #[serde(deserialize_with = "deserialize_decimal_from_str")]
    pub position: Decimal,
    #[serde(deserialize_with = "deserialize_decimal_from_str")]
    pub avg_entry_price: Decimal,
    #[serde(deserialize_with = "deserialize_decimal_from_str")]
    pub position_value: Decimal,
    #[serde(deserialize_with = "deserialize_decimal_from_str")]
    pub unrealized_pnl: Decimal,
    #[serde(deserialize_with = "deserialize_decimal_from_str")]
    pub realized_pnl: Decimal,
    #[serde(deserialize_with = "deserialize_decimal_from_str")]
    pub liquidation_price: Decimal,
    #[serde(default, deserialize_with = "deserialize_optional_decimal")]
    pub total_funding_paid_out: Option<Decimal>,
    pub margin_mode: i32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub margin_set_flag: Option<i32>,
    #[serde(deserialize_with = "deserialize_decimal_from_str")]
    pub allocated_margin: Decimal,
    #[serde(default, deserialize_with = "deserialize_optional_decimal")]
    pub total_discount: Option<Decimal>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LighterPoolShares {
    pub public_pool_index: i64,
    pub shares_amount: i64,
    #[serde(deserialize_with = "deserialize_decimal_from_str")]
    pub entry_usdc: Decimal,
    #[serde(deserialize_with = "deserialize_decimal_from_str")]
    pub principal_amount: Decimal,
    pub entry_timestamp: u64,
}

/// Inner shape of the `user_stats.stats.cross_stats` and `.total_stats`
/// substructs. Every field is a stringified decimal on the wire and
/// denominated in the deployment settlement currency.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LighterUserStatsScoped {
    #[serde(deserialize_with = "deserialize_decimal_from_str")]
    pub available_balance: Decimal,
    #[serde(deserialize_with = "deserialize_decimal_from_str")]
    pub buying_power: Decimal,
    #[serde(deserialize_with = "deserialize_decimal_from_str")]
    pub collateral: Decimal,
    #[serde(deserialize_with = "deserialize_decimal_from_str")]
    pub leverage: Decimal,
    #[serde(deserialize_with = "deserialize_decimal_from_str")]
    pub margin_usage: Decimal,
    #[serde(deserialize_with = "deserialize_decimal_from_str")]
    pub portfolio_value: Decimal,
}

/// Body of the `user_stats` frame. Top-level equity numbers mirror
/// `total_stats`; `cross_stats` reports cross-margin equity only.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LighterUserStats {
    #[serde(default)]
    pub account_trading_mode: i32,
    #[serde(deserialize_with = "deserialize_decimal_from_str")]
    pub available_balance: Decimal,
    #[serde(deserialize_with = "deserialize_decimal_from_str")]
    pub buying_power: Decimal,
    #[serde(deserialize_with = "deserialize_decimal_from_str")]
    pub collateral: Decimal,
    #[serde(deserialize_with = "deserialize_decimal_from_str")]
    pub leverage: Decimal,
    #[serde(deserialize_with = "deserialize_decimal_from_str")]
    pub margin_usage: Decimal,
    #[serde(deserialize_with = "deserialize_decimal_from_str")]
    pub portfolio_value: Decimal,
    pub cross_stats: Option<LighterUserStatsScoped>,
    pub total_stats: Option<LighterUserStatsScoped>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LighterAsset {
    pub symbol: Ustr,
    pub asset_id: i16,
    /// Spot-side balance for this asset.
    #[serde(deserialize_with = "deserialize_decimal_from_str")]
    pub balance: Decimal,
    /// Spot-side amount reserved by resting spot orders.
    #[serde(deserialize_with = "deserialize_decimal_from_str")]
    pub locked_balance: Decimal,
    /// Perp-side collateral for this asset. Defaults to zero when the wire
    /// omits the field (spot-only frames).
    #[serde(default, deserialize_with = "deserialize_decimal_from_str")]
    pub margin_balance: Decimal,
    /// Per-asset margin treatment. Observed values: "disabled" (asset not
    /// pledged as collateral). Defaults to empty when the wire omits it.
    #[serde(default)]
    pub margin_mode: Ustr,
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_from_str",
        skip_serializing_if = "Option::is_none"
    )]
    pub multiplier: Option<Decimal>,
}

#[derive(Deserialize)]
struct JsonDecimal(#[serde(deserialize_with = "deserialize_decimal_native")] Decimal);

fn deserialize_optional_decimal_map<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<AHashMap<Ustr, Decimal>>, D::Error> {
    let values = Option::<AHashMap<Ustr, JsonDecimal>>::deserialize(deserializer)?;
    Ok(values.map(|values| {
        values
            .into_iter()
            .map(|(key, value)| (key, value.0))
            .collect()
    }))
}

fn deserialize_trade_vec<'de, D>(deserializer: D) -> Result<Vec<LighterTrade>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct TradeVecVisitor;

    impl<'de> Visitor<'de> for TradeVecVisitor {
        type Value = Vec<LighterTrade>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("trade array, object keyed by market, or null")
        }

        fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(Vec::new())
        }

        fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(Vec::new())
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            let mut trades = Vec::with_capacity(seq.size_hint().unwrap_or(0));
            while let Some(trade) = seq.next_element::<LighterTrade>()? {
                trades.push(trade);
            }

            Ok(trades)
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut trades = Vec::new();
            while let Some((_, mut market_trades)) =
                map.next_entry::<IgnoredAny, Vec<LighterTrade>>()?
            {
                trades.append(&mut market_trades);
            }

            Ok(trades)
        }
    }

    deserializer.deserialize_any(TradeVecVisitor)
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use rstest::rstest;
    use rust_decimal_macros::dec;
    use serde_json::Value;

    use super::*;
    use crate::common::enums::{
        LighterOrderKind, LighterOrderStatus, LighterOrderTimeInForce, LighterTradeType,
        LighterTriggerStatus,
    };

    const WS_ORDER_BOOK_UPDATE: &str = include_str!("../../test_data/ws_order_book_update.json");
    const WS_ORDER_BOOK_SUBSCRIBED: &str =
        include_str!("../../test_data/ws_order_book_subscribed.json");
    const WS_ORDER_BOOK_SUBSCRIBED_EMPTY: &str =
        include_str!("../../test_data/ws_order_book_subscribed_empty.json");
    const WS_TRADE_UPDATE: &str = include_str!("../../test_data/ws_trade_update.json");
    const WS_TRADE_SUBSCRIBED: &str = include_str!("../../test_data/ws_trade_subscribed.json");
    const WS_TICKER_UPDATE: &str = include_str!("../../test_data/ws_ticker_update.json");
    const WS_TICKER_SUBSCRIBED: &str = include_str!("../../test_data/ws_ticker_subscribed.json");
    const WS_TICKER_SUBSCRIBED_EMPTY: &str =
        include_str!("../../test_data/ws_ticker_subscribed_empty.json");
    const WS_MARKET_STATS_UPDATE_SINGLE: &str =
        include_str!("../../test_data/ws_market_stats_update_single.json");
    const WS_MARKET_STATS_SUBSCRIBED_SINGLE: &str =
        include_str!("../../test_data/ws_market_stats_subscribed_single.json");
    const WS_MARKET_STATS_UPDATE_ALL: &str =
        include_str!("../../test_data/ws_market_stats_update_all.json");
    const WS_MARKET_STATS_UPDATE_SINGLE_WIDENED: &str =
        include_str!("../../test_data/ws_market_stats_update_single_widened.json");
    const WS_SPOT_MARKET_STATS_UPDATE_SINGLE: &str =
        include_str!("../../test_data/ws_spot_market_stats_update_single.json");
    const WS_SPOT_MARKET_STATS_SUBSCRIBED_SINGLE: &str =
        include_str!("../../test_data/ws_spot_market_stats_subscribed_single.json");
    const WS_SPOT_MARKET_STATS_UPDATE_ALL: &str =
        include_str!("../../test_data/ws_spot_market_stats_update_all.json");
    const WS_SPOT_MARKET_STATS_UPDATE_SINGLE_WIDENED: &str =
        include_str!("../../test_data/ws_spot_market_stats_update_single_widened.json");
    const WS_SPOT_MARKET_STATS_SUBSCRIBED_SINGLE_EMPTY_MID: &str =
        include_str!("../../test_data/ws_spot_market_stats_subscribed_single_empty_mid.json");
    const WS_ACCOUNT_ALL_ASSETS_UPDATE: &str =
        include_str!("../../test_data/ws_account_all_assets_update.json");
    const WS_ACCOUNT_ORDERS_UPDATE: &str =
        include_str!("../../test_data/ws_account_orders_update.json");
    const WS_ACCOUNT_TX_METADATA: &str =
        include_str!("../../test_data/ws_account_tx_metadata.json");
    const WS_ACCOUNT_ALL_TRADES_UPDATE: &str =
        include_str!("../../test_data/ws_account_all_trades_update.json");
    const WS_ACCOUNT_ALL_POSITIONS_UPDATE: &str =
        include_str!("../../test_data/ws_account_all_positions_update.json");
    const WS_HEIGHT_UPDATE: &str = include_str!("../../test_data/ws_height_update.json");
    const WS_CANDLE_SUBSCRIBED: &str = include_str!("../../test_data/ws_candle_subscribed.json");
    const WS_CANDLE_UPDATE: &str = include_str!("../../test_data/ws_candle_update.json");

    #[rstest]
    #[case("subscribed/account_all_positions")]
    #[case("update/account_all_positions")]
    fn test_funding_decimal_maps(#[case] kind: &str) {
        let value = serde_json::json!({
            "type": kind,
            "channel": "account_all_positions:7",
            "positions": {},
            "last_funding_round": {"1": 9_007_199_254_740_993_u64, "3": 1.25},
            "last_funding_discount": {
                "2": "0.1234567890123456789012345678",
                "4": "0.12345678901234567890123456789"
            }
        });
        let text = value.to_string();

        for frame in [
            serde_json::from_str::<LighterWsFrame>(&text).unwrap(),
            serde_json::from_value(value).unwrap(),
        ] {
            let (round, discount) = funding_maps(frame);
            assert_eq!(
                round.unwrap(),
                AHashMap::from_iter([
                    (Ustr::from("1"), Decimal::from(9_007_199_254_740_993_u64)),
                    (Ustr::from("3"), Decimal::new(125, 2))
                ])
            );
            assert_eq!(
                discount.unwrap(),
                AHashMap::from_iter([
                    (
                        Ustr::from("2"),
                        Decimal::from_str_exact("0.1234567890123456789012345678").unwrap()
                    ),
                    (
                        Ustr::from("4"),
                        Decimal::from_str_exact("0.1234567890123456789012345679").unwrap()
                    ),
                ])
            );
        }
    }

    #[rstest]
    fn test_funding_decimal_maps_absent(
        #[values("subscribed/account_all_positions", "update/account_all_positions")] kind: &str,
        #[values(false, true)] explicit_null: bool,
    ) {
        let mut value = serde_json::json!({
            "type": kind,
            "channel": "account_all_positions:7",
            "positions": {},
        });

        if explicit_null {
            value["last_funding_round"] = serde_json::Value::Null;
            value["last_funding_discount"] = serde_json::Value::Null;
        }

        let text = value.to_string();

        for frame in [
            serde_json::from_str::<LighterWsFrame>(&text).unwrap(),
            serde_json::from_value(value).unwrap(),
        ] {
            assert_eq!(funding_maps(frame), (None, None));
        }
    }

    type FundingMap = Option<AHashMap<Ustr, Decimal>>;

    fn funding_maps(frame: LighterWsFrame) -> (FundingMap, FundingMap) {
        match frame {
            LighterWsFrame::AccountAllPositionsSnapshot {
                last_funding_round,
                last_funding_discount,
                ..
            }
            | LighterWsFrame::AccountAllPositions {
                last_funding_round,
                last_funding_discount,
                ..
            } => (last_funding_round, last_funding_discount),
            _ => panic!("expected account positions"),
        }
    }

    #[rstest]
    fn test_subscription_request_serializes_public_channel() {
        let channel = LighterWsChannel::OrderBook(0).subscription_channel();
        let request = LighterWsRequest::subscribe(channel);

        let json = serde_json::to_string(&request).unwrap();

        assert_eq!(
            serde_json::from_str::<Value>(&json).unwrap(),
            serde_json::json!({
                "type": "subscribe",
                "channel": "order_book/0",
            }),
        );
    }

    #[rstest]
    fn test_subscription_request_serializes_auth_channel() {
        let channel = LighterWsChannel::AccountOrders {
            market_index: 0,
            account_index: 1234,
        }
        .subscription_channel();

        let request = LighterWsRequest::subscribe_auth(channel, "token");

        let json = serde_json::to_string(&request).unwrap();

        assert_eq!(
            serde_json::from_str::<Value>(&json).unwrap(),
            serde_json::json!({
                "type": "subscribe",
                "channel": "account_orders/0/1234",
                "auth": "token",
            }),
        );
    }

    #[rstest]
    fn test_subscribe_request_debug_redacts_auth_token() {
        let token = "schnorr-signature-bytes-do-not-leak";
        let mut request = LighterWsRequest::subscribe_auth("account_all/123", token);

        let dbg = format!("{request:?}");

        assert!(
            !dbg.contains(token),
            "Debug output must not contain the auth token, found: {dbg}",
        );
        assert!(dbg.contains(REDACTED));

        request.zeroize();
        assert!(matches!(
            &request,
            LighterWsRequest::Subscribe { auth: None, .. }
        ));
    }

    #[rstest]
    #[case(LighterWsChannelKind::OrderBook)]
    #[case(LighterWsChannelKind::Ticker)]
    #[case(LighterWsChannelKind::Trade)]
    #[case(LighterWsChannelKind::Candle)]
    #[case(LighterWsChannelKind::MarketStats)]
    #[case(LighterWsChannelKind::SpotMarketStats)]
    #[case(LighterWsChannelKind::BinaryOptionMarketStats)]
    #[case(LighterWsChannelKind::AccountAll)]
    #[case(LighterWsChannelKind::AccountOrders)]
    #[case(LighterWsChannelKind::AccountAllOrders)]
    #[case(LighterWsChannelKind::AccountAllTrades)]
    #[case(LighterWsChannelKind::AccountAllPositions)]
    #[case(LighterWsChannelKind::AccountAllAssets)]
    #[case(LighterWsChannelKind::Height)]
    fn test_channel_kind_wire_round_trip(#[case] kind: LighterWsChannelKind) {
        assert_eq!(
            LighterWsChannelKind::from_wire_str(kind.as_wire_str()),
            Some(kind),
        );
    }

    #[rstest]
    #[case("unknown_channel")]
    #[case("ORDER_BOOK")]
    #[case("")]
    #[case("order_book:0")]
    fn test_channel_kind_unknown_returns_none(#[case] input: &str) {
        assert_eq!(LighterWsChannelKind::from_wire_str(input), None);
    }

    #[rstest]
    fn test_order_book_frame_deserializes() {
        let frame: LighterWsFrame = serde_json::from_str(WS_ORDER_BOOK_UPDATE).unwrap();
        match frame {
            LighterWsFrame::OrderBook {
                channel,
                order_book,
                timestamp,
                ..
            } => {
                assert_eq!(channel, Ustr::from("order_book:0"));
                assert_eq!(order_book.asks.len(), 1);
                assert_eq!(
                    order_book.asks[0].price,
                    Decimal::from_str("2064.54").unwrap()
                );
                assert_eq!(timestamp, 1_774_884_082_326);
            }
            _ => panic!("expected order book frame"),
        }
    }

    #[rstest]
    fn test_trade_frame_deserializes() {
        let frame: LighterWsFrame = serde_json::from_str(WS_TRADE_UPDATE).unwrap();
        match frame {
            LighterWsFrame::Trade { trades, nonce, .. } => {
                assert_eq!(nonce, 8_630_448_841);
                assert_eq!(trades.len(), 1);
                assert_eq!(trades[0].trade_id_str.as_deref(), Some("16164557907"));
            }
            _ => panic!("expected trade frame"),
        }
    }

    #[rstest]
    fn test_trade_frame_deserializes_null_liquidations() {
        let payload = serde_json::json!({
            "type": "update/trade",
            "channel": "trade:1",
            "liquidation_trades": null,
            "nonce": 1,
            "trades": []
        });

        let frame: LighterWsFrame = serde_json::from_value(payload).unwrap();
        match frame {
            LighterWsFrame::Trade {
                liquidation_trades,
                trades,
                ..
            } => {
                assert!(liquidation_trades.is_empty());
                assert!(trades.is_empty());
            }
            _ => panic!("expected trade frame"),
        }
    }

    #[rstest]
    fn test_trade_frame_deserializes_object_trades() {
        let mut payload: Value = serde_json::from_str(WS_TRADE_UPDATE).unwrap();
        let trades = payload.get_mut("trades").unwrap().take();
        payload["trades"] = serde_json::json!({ "0": trades });

        let frame: LighterWsFrame = serde_json::from_value(payload).unwrap();
        match frame {
            LighterWsFrame::Trade { trades, .. } => {
                assert_eq!(trades.len(), 1);
                assert_eq!(trades[0].trade_id_str.as_deref(), Some("16164557907"));
            }
            _ => panic!("expected trade frame"),
        }
    }

    #[rstest]
    fn test_ticker_frame_deserializes() {
        let frame: LighterWsFrame = serde_json::from_str(WS_TICKER_UPDATE).unwrap();
        match frame {
            LighterWsFrame::Ticker {
                channel,
                nonce,
                ticker,
                timestamp,
                ..
            } => {
                assert_eq!(channel, Ustr::from("ticker:0"));
                assert_eq!(nonce, 9_182_390_020);
                assert_eq!(ticker.s, Ustr::from("ETH"));
                assert_eq!(ticker.a.price, Decimal::from_str("2064.48").unwrap());
                assert_eq!(ticker.b.size, Decimal::from_str("1.0392").unwrap());
                assert_eq!(timestamp, 1_774_883_844_933);
            }
            _ => panic!("expected ticker frame"),
        }
    }

    // The venue tags the initial state for each public stream as
    // `subscribed/<channel>` and only switches to `update/<channel>` for
    // incremental frames; the snapshot variants must round-trip even though
    // they share field shapes with their `update/*` counterparts.
    #[rstest]
    fn test_order_book_snapshot_frame_deserializes() {
        let frame: LighterWsFrame = serde_json::from_str(WS_ORDER_BOOK_SUBSCRIBED).unwrap();
        match frame {
            LighterWsFrame::OrderBookSnapshot {
                channel,
                order_book,
                timestamp,
                ..
            } => {
                assert_eq!(channel, Ustr::from("order_book:0"));
                assert_eq!(order_book.bids.len(), 1);
                assert_eq!(
                    order_book.bids[0].price,
                    Decimal::from_str("2000.00").unwrap()
                );
                assert_eq!(order_book.asks.len(), 2);
                assert_eq!(
                    order_book.asks[0].price,
                    Decimal::from_str("2325.00").unwrap()
                );
                assert_eq!(order_book.nonce, 904_845);
                assert_eq!(timestamp, 1_778_138_582_602);
            }
            _ => panic!("expected order book snapshot frame, was {frame:?}"),
        }
    }

    #[rstest]
    fn test_empty_order_book_snapshot_frame_deserializes() {
        let frame: LighterWsFrame = serde_json::from_str(WS_ORDER_BOOK_SUBSCRIBED_EMPTY).unwrap();
        match frame {
            LighterWsFrame::OrderBookSnapshot {
                channel,
                last_updated_at,
                order_book,
                timestamp,
                ..
            } => {
                assert_eq!(channel, Ustr::from("order_book:39"));
                assert_eq!(last_updated_at, 0);
                assert!(order_book.asks.is_empty());
                assert!(order_book.bids.is_empty());
                assert_eq!(order_book.offset, 1);
                assert_eq!(order_book.nonce, 0);
                assert_eq!(timestamp, 1_778_138_582_602);
            }
            _ => panic!("expected empty order book snapshot frame, was {frame:?}"),
        }
    }

    #[rstest]
    fn test_ticker_snapshot_frame_deserializes() {
        let frame: LighterWsFrame = serde_json::from_str(WS_TICKER_SUBSCRIBED).unwrap();
        match frame {
            LighterWsFrame::TickerSnapshot {
                channel,
                nonce,
                ticker,
                timestamp,
                ..
            } => {
                assert_eq!(channel, Ustr::from("ticker:0"));
                assert_eq!(nonce, 904_895);
                assert_eq!(ticker.s, Ustr::from("ETH"));
                assert_eq!(ticker.a.price, Decimal::from_str("2325.00").unwrap());
                assert_eq!(ticker.b.price, Decimal::from_str("2000.00").unwrap());
                assert_eq!(timestamp, 1_778_138_582_640);
            }
            _ => panic!("expected ticker snapshot frame, was {frame:?}"),
        }
    }

    #[rstest]
    fn test_empty_ticker_snapshot_frame_deserializes() {
        let frame: LighterWsFrame = serde_json::from_str(WS_TICKER_SUBSCRIBED_EMPTY).unwrap();
        match frame {
            LighterWsFrame::TickerSnapshot {
                channel,
                last_updated_at,
                nonce,
                ticker,
                timestamp,
                ..
            } => {
                assert_eq!(channel, Ustr::from("ticker:39"));
                assert_eq!(last_updated_at, 0);
                assert_eq!(nonce, 2_475_051);
                assert_eq!(ticker.s, Ustr::from("ADA"));
                assert_eq!(ticker.a.price, Decimal::ZERO);
                assert_eq!(ticker.a.size, Decimal::ZERO);
                assert_eq!(ticker.b.price, Decimal::ZERO);
                assert_eq!(ticker.b.size, Decimal::ZERO);
                assert_eq!(timestamp, 1_778_138_582_640);
            }
            _ => panic!("expected empty ticker snapshot frame, was {frame:?}"),
        }
    }

    #[rstest]
    fn test_trade_snapshot_frame_deserializes() {
        let frame: LighterWsFrame = serde_json::from_str(WS_TRADE_SUBSCRIBED).unwrap();
        match frame {
            LighterWsFrame::TradeSnapshot {
                channel,
                nonce,
                trades,
                ..
            } => {
                assert_eq!(channel, Ustr::from("trade:0"));
                assert_eq!(nonce, 8_630_448_841);
                assert_eq!(trades.len(), 1);
                assert_eq!(trades[0].trade_id_str.as_deref(), Some("16164557907"));
            }
            _ => panic!("expected trade snapshot frame, was {frame:?}"),
        }
    }

    #[rstest]
    fn test_market_stats_frame_deserializes_single_payload() {
        let frame: LighterWsFrame = serde_json::from_str(WS_MARKET_STATS_UPDATE_SINGLE).unwrap();
        match frame {
            LighterWsFrame::MarketStats {
                channel,
                market_stats: LighterMarketStatsPayload::One(stats),
                timestamp,
            } => {
                assert_eq!(channel, Ustr::from("market_stats:0"));
                assert_eq!(stats.symbol, Ustr::from("ETH"));
                assert_eq!(stats.market_id, 0);
                assert_eq!(stats.mark_price, Decimal::from_str("2064.47").unwrap());
                assert_eq!(
                    stats.daily_base_token_volume,
                    Decimal::new(1_999_586_931, 4),
                );
                assert_eq!(timestamp, 1_774_883_844_933);
            }
            _ => panic!("expected single market stats frame"),
        }
    }

    #[rstest]
    fn test_market_stats_subscribed_frame_deserializes_single_payload() {
        let frame: LighterWsFrame =
            serde_json::from_str(WS_MARKET_STATS_SUBSCRIBED_SINGLE).unwrap();

        match frame {
            LighterWsFrame::MarketStats {
                channel,
                market_stats: LighterMarketStatsPayload::One(stats),
                timestamp,
            } => {
                assert_eq!(channel, Ustr::from("market_stats:1"));
                assert_eq!(stats.symbol, Ustr::from("BTC"));
                assert_eq!(stats.market_id, 1);
                assert_eq!(stats.mark_price, Decimal::from_str("64356.3").unwrap());
                assert_eq!(timestamp, 1_780_546_209_291);
            }
            _ => panic!("expected subscribed market stats frame"),
        }
    }

    #[rstest]
    fn test_market_stats_frame_deserializes_all_payload() {
        let frame: LighterWsFrame = serde_json::from_str(WS_MARKET_STATS_UPDATE_ALL).unwrap();
        match frame {
            LighterWsFrame::MarketStats {
                market_stats: LighterMarketStatsPayload::All(stats),
                ..
            } => {
                assert_eq!(stats.len(), 1);
                let stats = stats.get(&Ustr::from("0")).unwrap();
                assert_eq!(stats.symbol, Ustr::from("ETH"));
                assert_eq!(
                    stats.open_interest,
                    Decimal::from_str("27250.8411").unwrap()
                );
            }
            _ => panic!("expected all market stats frame"),
        }
    }

    #[rstest]
    fn test_market_stats_frame_deserializes_widened_market_id() {
        let frame: LighterWsFrame =
            serde_json::from_str(WS_MARKET_STATS_UPDATE_SINGLE_WIDENED).unwrap();

        match frame {
            LighterWsFrame::MarketStats {
                channel,
                market_stats: LighterMarketStatsPayload::One(stats),
                timestamp,
            } => {
                assert_eq!(channel, Ustr::from("market_stats:40000"));
                assert_eq!(stats.symbol, Ustr::from("FUTURE"));
                assert_eq!(stats.market_id, 40_000);
                assert_eq!(stats.mark_price, Decimal::from_str("12.47").unwrap());
                assert_eq!(timestamp, 1_774_883_844_933);
            }
            _ => panic!("expected single market stats frame"),
        }
    }

    #[rstest]
    fn test_spot_market_stats_frame_deserializes_widened_market_id() {
        let frame: LighterWsFrame =
            serde_json::from_str(WS_SPOT_MARKET_STATS_UPDATE_SINGLE_WIDENED).unwrap();

        match frame {
            LighterWsFrame::SpotMarketStats {
                channel,
                spot_market_stats: LighterSpotMarketStatsPayload::One(stats),
                timestamp,
            } => {
                assert_eq!(channel, Ustr::from("spot_market_stats:50000"));
                assert_eq!(stats.symbol, Ustr::from("FUTURE/USDC"));
                assert_eq!(stats.market_id, 50_000);
                assert_eq!(stats.mid_price, Decimal::from_str("1.000001").unwrap());
                assert_eq!(timestamp, 1_774_883_844_933);
            }
            _ => panic!("expected single spot market stats frame"),
        }
    }

    #[rstest]
    #[case::empty_bid("", None)]
    #[case::populated_bid("2530.75", Some(dec!(2530.75)))]
    fn test_spot_market_stats_frame_deserializes_empty_mid_as_zero(
        #[case] bid: &str,
        #[case] expected_bid: Option<Decimal>,
    ) {
        let json = WS_SPOT_MARKET_STATS_SUBSCRIBED_SINGLE_EMPTY_MID.replace(
            r#""best_bid_price": """#,
            &format!(r#""best_bid_price": "{bid}""#),
        );
        let frame: LighterWsFrame = serde_json::from_str(&json).unwrap();
        match frame {
            LighterWsFrame::SpotMarketStats {
                channel,
                spot_market_stats: LighterSpotMarketStatsPayload::One(stats),
                timestamp,
            } => {
                assert_eq!(channel, Ustr::from("spot_market_stats:4098"));
                assert_eq!(stats.symbol, Ustr::from("ETH/USDC"));
                assert_eq!(stats.market_id, 4098);
                assert_eq!(stats.mid_price, Decimal::ZERO);
                assert_eq!(stats.best_ask_price, Some(dec!(2531.00)));
                assert_eq!(stats.best_bid_price, expected_bid);
                assert_eq!(stats.index_price, Decimal::from_str("2471.940000").unwrap());
                assert_eq!(timestamp, 1_789_706_424_060);
            }
            _ => panic!("expected single spot market stats frame"),
        }
    }

    #[rstest]
    fn test_spot_market_stats_frame_deserializes_single_payload() {
        let frame: LighterWsFrame =
            serde_json::from_str(WS_SPOT_MARKET_STATS_UPDATE_SINGLE).unwrap();

        match frame {
            LighterWsFrame::SpotMarketStats {
                channel,
                spot_market_stats: LighterSpotMarketStatsPayload::One(stats),
                timestamp,
            } => {
                assert_eq!(channel, Ustr::from("spot_market_stats:2048"));
                assert_eq!(stats.symbol, Ustr::from("USDC"));
                assert_eq!(stats.market_id, 2048);
                assert_eq!(stats.mid_price, Decimal::from_str("1.000001").unwrap());
                assert_eq!(stats.daily_base_token_volume, Decimal::from(1000));
                assert_eq!(timestamp, 1_774_883_844_933);
            }
            _ => panic!("expected single spot market stats frame"),
        }
    }

    #[rstest]
    fn test_spot_market_stats_subscribed_frame_deserializes_single_payload() {
        let frame: LighterWsFrame =
            serde_json::from_str(WS_SPOT_MARKET_STATS_SUBSCRIBED_SINGLE).unwrap();

        match frame {
            LighterWsFrame::SpotMarketStats {
                channel,
                spot_market_stats: LighterSpotMarketStatsPayload::One(stats),
                timestamp,
            } => {
                assert_eq!(channel, Ustr::from("spot_market_stats:2048"));
                assert_eq!(stats.symbol, Ustr::from("USDC"));
                assert_eq!(stats.market_id, 2048);
                assert_eq!(stats.mid_price, Decimal::from_str("1.000001").unwrap());
                assert_eq!(timestamp, 1_774_883_844_933);
            }
            _ => panic!("expected subscribed spot market stats frame"),
        }
    }

    #[rstest]
    fn test_spot_market_stats_frame_deserializes_all_payload() {
        let frame: LighterWsFrame = serde_json::from_str(WS_SPOT_MARKET_STATS_UPDATE_ALL).unwrap();
        match frame {
            LighterWsFrame::SpotMarketStats {
                spot_market_stats: LighterSpotMarketStatsPayload::All(stats),
                ..
            } => {
                assert_eq!(stats.len(), 1);
                let stats = stats.get(&Ustr::from("2048")).unwrap();
                assert_eq!(stats.symbol, Ustr::from("USDC"));
                assert_eq!(
                    stats.last_trade_price,
                    Decimal::from_str("1.000002").unwrap()
                );
            }
            _ => panic!("expected all spot market stats frame"),
        }
    }

    #[rstest]
    fn test_account_all_assets_frame_deserializes() {
        // Fixture is the captured production no-position payload: USDC
        // sits at asset_id=3, balance=10 on spot, margin_balance=40 on
        // perp, margin_mode="disabled", no spot-order reservation.
        let frame: LighterWsFrame = serde_json::from_str(WS_ACCOUNT_ALL_ASSETS_UPDATE).unwrap();
        match frame {
            LighterWsFrame::AccountAllAssets {
                assets,
                channel,
                timestamp,
                transaction_time,
            } => {
                assert_eq!(channel, Ustr::from("account_all_assets:1234"));
                let asset = assets.get(&Ustr::from("3")).unwrap();
                assert_eq!(asset.symbol, Ustr::from("USDC"));
                assert_eq!(asset.asset_id, 3);
                assert_eq!(asset.balance, Decimal::from_str("10.000000").unwrap());
                assert_eq!(asset.locked_balance, Decimal::ZERO);
                assert_eq!(
                    asset.margin_balance,
                    Decimal::from_str("40.000000").unwrap()
                );
                assert_eq!(asset.margin_mode, Ustr::from("disabled"));
                assert_eq!(timestamp, 1_781_161_199_648);
                assert_eq!(transaction_time, None);
            }
            _ => panic!("expected account all assets frame"),
        }
    }

    #[rstest]
    fn test_account_all_assets_subscribed_frame_deserializes() {
        let payload = serde_json::json!({
            "type": "subscribed/account_all_assets",
            "channel": "account_all_assets:1234",
            "timestamp": 1_778_751_230_509_u64,
            "assets": {
                "3": {
                    "asset_id": 3,
                    "balance": "9.660200",
                    "locked_balance": "0.000000",
                    "margin_balance": "9.955800",
                    "margin_mode": "disabled",
                    "symbol": "USDC"
                }
            }
        });

        let frame: LighterWsFrame = serde_json::from_value(payload).unwrap();
        match frame {
            LighterWsFrame::AccountAllAssets { assets, .. } => {
                assert_eq!(
                    assets.get(&Ustr::from("3")).unwrap().symbol,
                    Ustr::from("USDC")
                );
            }
            _ => panic!("expected account all assets frame"),
        }
    }

    #[rstest]
    fn test_account_orders_frame_deserializes() {
        let frame: LighterWsFrame = serde_json::from_str(WS_ACCOUNT_ORDERS_UPDATE).unwrap();
        match frame {
            LighterWsFrame::AccountOrders {
                account,
                channel,
                orders,
                ..
            } => {
                assert_eq!(account, 1234);
                assert_eq!(channel, Ustr::from("account_orders:0:1234"));
                let market_orders = orders.get(&Ustr::from("0")).unwrap();
                assert_eq!(market_orders.len(), 1);
                assert_eq!(market_orders[0].order_id, "281476929510110");
                assert_eq!(market_orders[0].nonce, 281_474_720_725_346);
                assert_eq!(
                    market_orders[0].filled_base_amount,
                    Decimal::from_str("0.0020").unwrap(),
                );
            }
            _ => panic!("expected account orders frame, was {frame:?}"),
        }
    }

    #[rstest]
    fn test_account_orders_subscribed_frame_deserializes() {
        let mut payload: serde_json::Value =
            serde_json::from_str(WS_ACCOUNT_ORDERS_UPDATE).unwrap();
        payload["type"] = serde_json::json!("subscribed/account_orders");

        let frame: LighterWsFrame = serde_json::from_value(payload).unwrap();

        assert!(matches!(frame, LighterWsFrame::AccountOrders { .. }));
    }

    #[rstest]
    fn test_account_all_orders_subscribed_frame_deserializes_empty_side() {
        let frame: LighterWsFrame = serde_json::from_str(
            r#"{
                "type": "subscribed/account_all_orders",
                "channel": "account_all_orders:1234",
                "orders": {
                    "3": [{
                        "order_index": 1,
                        "client_order_index": 2,
                        "order_id": "1",
                        "client_order_id": "2",
                        "market_index": 3,
                        "owner_account_index": 1234,
                        "initial_base_amount": "100",
                        "price": "0.100000",
                        "nonce": 1,
                        "remaining_base_amount": "100",
                        "is_ask": false,
                        "base_size": 100,
                        "base_price": 100000,
                        "filled_base_amount": "0",
                        "filled_quote_amount": "0.000000",
                        "side": "",
                        "type": "limit",
                        "time_in_force": "good-till-time",
                        "reduce_only": false,
                        "trigger_price": "0.000000",
                        "order_expiry": 1781170441337,
                        "status": "open",
                        "trigger_status": "na",
                        "trigger_time": 0,
                        "parent_order_index": 0,
                        "parent_order_id": "0",
                        "to_trigger_order_id_0": "0",
                        "to_trigger_order_id_1": "0",
                        "to_cancel_order_id_0": "0",
                        "integrator_fee_collector_index": "",
                        "integrator_taker_fee": "",
                        "integrator_maker_fee": "",
                        "block_height": 1,
                        "timestamp": 1778751241,
                        "created_at": 1778751241,
                        "updated_at": 1778751241,
                        "transaction_time": 1778751241772524
                    }]
                }
            }"#,
        )
        .unwrap();

        match frame {
            LighterWsFrame::AccountAllOrdersSnapshot { orders, .. } => {
                let order = &orders.get(&Ustr::from("3")).unwrap()[0];
                assert_eq!(order.side, None);
                assert!(!order.is_ask);
            }
            _ => panic!("expected account all orders snapshot frame, was {frame:?}"),
        }
    }

    #[rstest]
    fn test_account_all_trades_frame_deserializes() {
        let frame: LighterWsFrame = serde_json::from_str(WS_ACCOUNT_ALL_TRADES_UPDATE).unwrap();
        match frame {
            LighterWsFrame::AccountAllTrades { channel, trades } => {
                assert_eq!(channel, Ustr::from("account_all_trades:1234"));
                let market_trades = trades.get(&Ustr::from("0")).unwrap();
                assert_eq!(market_trades.len(), 1);
                assert_eq!(market_trades[0].bid_account_id, 1234);
                assert_eq!(market_trades[0].taker_fee, Some(196));
            }
            _ => panic!("expected account all trades frame, was {frame:?}"),
        }
    }

    #[rstest]
    fn test_order_metadata_is_retained_in_rest_and_ws() {
        use crate::http::models::LighterOrders;

        let mut rest: serde_json::Value =
            serde_json::from_str(include_str!("../../test_data/http_orders.json")).unwrap();
        let order = &mut rest["orders"][0];
        order["market_kind"] = "perps".into();
        order["market_symbol"] = "ETH".into();
        order["order_flags"] = 9_007_199_254_740_993_i64.into();
        order["integrator_fee_collector_index"] = "723813".into();
        order["integrator_maker_fee"] = "0.125".into();
        order["integrator_taker_fee"] = "0.375".into();
        let frame: LighterWsFrame = serde_json::from_value(serde_json::json!({
            "type": "update/account_all_orders",
            "channel": "account_all_orders:7",
            "orders": {"0": [order]},
        }))
        .unwrap();
        let rest: LighterOrders = serde_json::from_value(rest).unwrap();

        let LighterWsFrame::AccountAllOrders { orders, .. } = frame else {
            panic!("expected account orders update, was {frame:?}");
        };

        let order = &rest.orders[0];
        assert_eq!(order.market_kind, Some(Ustr::from("perps")));
        assert_eq!(order.market_symbol, Some(Ustr::from("ETH")));
        assert_eq!(order.order_flags, Some(9_007_199_254_740_993));
        assert_eq!(order.integrator_fee_collector_index, "723813");
        assert_eq!(order.integrator_maker_fee, dec!(0.125));
        assert_eq!(order.integrator_taker_fee, dec!(0.375));
        assert_eq!(orders[&Ustr::from("0")], rest.orders);
    }

    #[rstest]
    fn test_binary_option_normal_and_settlement_trades_in_rest_and_websocket() {
        use crate::http::models::LighterTrades;

        let json = include_str!("../../test_data/http_binary_option_trades.json");
        let rest: LighterTrades = serde_json::from_str(json).unwrap();
        let raw: Value = serde_json::from_str(json).unwrap();
        let frame: LighterWsFrame = serde_json::from_value(serde_json::json!({
            "type": "update/account_all_trades",
            "channel": "account_all_trades:7",
            "trades": {"17843": [&raw["trades"][0]], "17840": [&raw["trades"][1]]},
        }))
        .unwrap();

        let LighterWsFrame::AccountAllTrades { channel, trades } = frame else {
            panic!("expected account trades update");
        };

        let [normal, settlement] = rest.trades.as_slice() else {
            panic!("expected a normal trade and settlement");
        };

        assert_eq!(channel, Ustr::from("account_all_trades:7"));
        assert_eq!(
            trades[&Ustr::from("17843")].as_slice(),
            std::slice::from_ref(normal)
        );
        assert_eq!(
            trades[&Ustr::from("17840")].as_slice(),
            std::slice::from_ref(settlement)
        );
        assert_eq!(normal.trade_type, LighterTradeType::Trade);
        assert_eq!(normal.trade_id, 43_058_687_804);
        assert_eq!(normal.market_id, 17843);
        assert_eq!(normal.market_kind, Some(Ustr::from("bo")));
        assert_eq!(normal.ask_id, 311_592_799_218_942_827);
        assert_eq!(normal.bid_id, 311_874_274_195_149_808);
        assert_eq!(normal.size, dec!(10.0000));
        assert_eq!(normal.price, dec!(0.13));
        assert_eq!(normal.usd_amount, dec!(1.300000));
        assert_eq!(normal.timestamp, 1_797_500_302_721);
        assert_eq!(normal.transaction_time, 1_797_500_302_748_350);
        assert_eq!(normal.taker_fee, Some(6655));

        assert_eq!(settlement.trade_type, LighterTradeType::MarketSettlement);
        assert_eq!(settlement.trade_id, 43_058_679_767);
        assert_eq!(settlement.market_id, 17840);
        assert_eq!(settlement.market_kind, Some(Ustr::from("bo")));
        assert_eq!(settlement.ask_id, 0);
        assert_eq!(settlement.bid_id, 0);
        assert_eq!(settlement.size, dec!(5.5600));
        assert_eq!(settlement.price, dec!(1.00));
        assert_eq!(settlement.usd_amount, dec!(0.000000));
        assert_eq!(settlement.timestamp, 1_797_499_984_002);
        assert_eq!(settlement.transaction_time, 1_797_499_984_059_356);
        assert_eq!(settlement.taker_fee, None);
        assert_eq!(settlement.maker_fee, None);
    }

    #[rstest]
    #[case::snapshot(
        "subscribed/bo_market_stats",
        LighterBinaryOptionMarketStatsFrameKind::Snapshot,
        false
    )]
    #[case::update_all(
        "update/bo_market_stats",
        LighterBinaryOptionMarketStatsFrameKind::Update,
        true
    )]
    fn test_binary_option_market_stats_decode_single_and_keyed(
        #[case] kind: &str,
        #[case] expected_kind: LighterBinaryOptionMarketStatsFrameKind,
        #[case] all: bool,
    ) {
        let stats = r#"{
            "symbol": "EXAMPLE-A",
            "market_id": 4331,
            "mid_price": "0.345",
            "best_ask_price": "0.349",
            "best_bid_price": "0.341",
            "last_trade_price": "0.351",
            "daily_base_token_volume": 19.875,
            "daily_quote_token_volume": 49000000000.000004,
            "daily_price_low": 0.125,
            "daily_price_high": 0.875,
            "daily_price_change": -0.25,
            "lifetime_quote_token_volume": 21.625,
            "lifetime_base_token_volume": 19.875,
            "open_interest": "37.250",
            "status": "settled",
            "outcome": 2
        }"#;

        let (channel, payload) = if all {
            let second = stats.replace("4331", "4332").replace("0.345", "");

            (
                "bo_market_stats:all",
                format!(r#"{{"4331":{stats},"4332":{second}}}"#),
            )
        } else {
            ("bo_market_stats:4331", stats.to_string())
        };

        let timestamp = 1_797_500_246_746_u64;
        let text = format!(
            r#"{{"type":"{kind}","channel":"{channel}","bo_market_stats":{payload},"timestamp":{timestamp}}}"#,
        );
        let frame: LighterBinaryOptionMarketStatsFrame = serde_json::from_str(&text).unwrap();
        let serialized = serde_json::to_string(&frame).unwrap();
        let round_trip: LighterBinaryOptionMarketStatsFrame =
            serde_json::from_str(&serialized).unwrap();

        assert_eq!(round_trip, frame);
        assert_eq!(frame.kind, expected_kind);
        assert_eq!(frame.channel, Ustr::from(channel));
        assert_eq!(frame.timestamp, timestamp);

        let first = match (all, frame.bo_market_stats) {
            (true, LighterBinaryOptionMarketStatsPayload::All(mut stats)) => {
                assert_eq!(stats.len(), 2);
                let second = &stats[&Ustr::from("4332")];

                assert_eq!(second.market_id, 4332);
                assert_eq!(second.mid_price, None);
                stats.remove(&Ustr::from("4331")).unwrap()
            }
            (false, LighterBinaryOptionMarketStatsPayload::One(stats)) => *stats,
            _ => panic!("expected market stats payload matching the subscription"),
        };

        assert_eq!(first.market_id, 4331);
        assert_eq!(first.mid_price, Some(dec!(0.345)));
        assert_eq!(first.daily_quote_token_volume, dec!(49000000000.000004));
        assert_eq!(first.open_interest, dec!(37.250));
        assert_eq!(first.outcome, 2);
    }

    #[rstest]
    #[case::all_snapshot("subscribed/account_all", "account_all:7", true)]
    #[case::all_update("update/account_all", "account_all:7", true)]
    #[case::market_snapshot("subscribed/account_market", "account_market:4206:7", false)]
    #[case::market_update("update/account_market", "account_market:4206:7", false)]
    fn test_binary_option_positions_in_aggregate_account_frames(
        #[case] kind: &str,
        #[case] channel: &str,
        #[case] all: bool,
    ) {
        let position = serde_json::json!({
            "market_id": 4206,
            "sign": -1,
            "size": "8.0000",
            "entry_quote": "1.200000",
            "avg_entry_price": "0.15",
        });
        let timestamp = 1_797_485_318_299_670_i64;
        let mut value = serde_json::json!({
            "type": kind,
            "channel": channel,
            "transaction_time": timestamp,
        });

        if all {
            value["bo_positions"] = serde_json::json!({"4206": position});
        } else {
            value["bo_position"] = position;
        }

        let frame: LighterWsFrame = serde_json::from_value(value).unwrap();

        let position = LighterBinaryOptionPosition {
            market_id: 4206,
            sign: -1,
            size: dec!(8.0000),
            entry_quote: dec!(1.200000),
            avg_entry_price: dec!(0.15),
        };

        let channel = Ustr::from(channel);
        let transaction_time = Some(timestamp);

        let expected =
            match kind {
                "subscribed/account_all" => LighterWsFrame::AccountAllSnapshot {
                    channel,
                    bo_positions: Some(LighterBinaryOptionPositions::Positions(AHashMap::from([
                        (Ustr::from("4206"), position),
                    ]))),
                    transaction_time,
                },
                "update/account_all" => LighterWsFrame::AccountAll {
                    channel,
                    bo_positions: Some(LighterBinaryOptionPositions::Positions(AHashMap::from([
                        (Ustr::from("4206"), position),
                    ]))),
                    transaction_time,
                },
                "subscribed/account_market" => LighterWsFrame::AccountMarketSnapshot {
                    channel,
                    bo_position: Some(LighterBinaryOptionPositions::Positions(Some(position))),
                    transaction_time,
                },
                _ => LighterWsFrame::AccountMarket {
                    channel,
                    bo_position: Some(LighterBinaryOptionPositions::Positions(Some(position))),
                    transaction_time,
                },
            };

        assert_eq!(frame, expected);
        let serialized = serde_json::to_value(&frame).unwrap();
        let round_trip: LighterWsFrame = serde_json::from_value(serialized.clone()).unwrap();

        assert_eq!(serialized["type"], kind);
        assert_eq!(round_trip, frame);
    }

    #[rstest]
    #[case::missing(None, None)]
    #[case::empty(Some(Value::Null), Some(LighterBinaryOptionPositions::Positions(None)))]
    #[case::invalid(
        Some(serde_json::json!({
            "market_id": 4206, "sign": -1, "size": "oops",
            "entry_quote": "1.200000", "avg_entry_price": "0.15"
        })),
        Some(LighterBinaryOptionPositions::Malformed(serde_json::json!({
            "market_id": 4206, "sign": -1, "size": "oops",
            "entry_quote": "1.200000", "avg_entry_price": "0.15"
        })))
    )]
    fn test_binary_option_account_market_distinguishes_position_states(
        #[case] input: Option<Value>,
        #[case] expected: Option<LighterBinaryOptionPositions<Option<LighterBinaryOptionPosition>>>,
    ) {
        let mut value = serde_json::json!({
            "type": "update/account_market",
            "channel": "account_market:4206:7",
            "transaction_time": 1_797_485_318_299_670_i64,
        });

        if let Some(input) = input {
            value["bo_position"] = input;
        }

        let frame: LighterWsFrame = serde_json::from_value(value).unwrap();

        assert_eq!(
            frame,
            LighterWsFrame::AccountMarket {
                channel: Ustr::from("account_market:4206:7"),
                bo_position: expected,
                transaction_time: Some(1_797_485_318_299_670),
            }
        );
    }

    #[rstest]
    fn test_binary_option_position_deltas_distinguish_missing_empty_and_malformed() {
        let mut value: Value = serde_json::from_str(WS_ACCOUNT_ALL_POSITIONS_UPDATE).unwrap();
        value["transaction_time"] = 1_797_485_318_299_670_i64.into();
        let malformed = serde_json::json!({
            "4206": {"market_id": 4206, "sign": -1, "size": "oops"}
        });
        let invalid_sign = serde_json::json!({
            "4206": {
                "market_id": 4206, "sign": 2, "size": "8.0000",
                "entry_quote": "1.200000", "avg_entry_price": "0.15"
            }
        });

        let cases = [
            (None, None),
            (
                Some(serde_json::json!({})),
                Some(LighterBinaryOptionPositions::Positions(AHashMap::new())),
            ),
            (
                Some(malformed.clone()),
                Some(LighterBinaryOptionPositions::Malformed(malformed)),
            ),
            (
                Some(invalid_sign.clone()),
                Some(LighterBinaryOptionPositions::Malformed(invalid_sign)),
            ),
            (
                Some(Value::Null),
                Some(LighterBinaryOptionPositions::Malformed(Value::Null)),
            ),
        ];

        for (input, expected) in cases {
            if let Some(input) = input {
                value["bo_positions"] = input;
            }

            let frame: LighterWsFrame = serde_json::from_value(value.clone()).unwrap();

            let LighterWsFrame::AccountAllPositions {
                bo_positions,
                positions,
                transaction_time,
                ..
            } = frame
            else {
                panic!("expected account positions delta");
            };

            assert_eq!(positions[&Ustr::from("0")].market_id, 0);
            assert_eq!(transaction_time, Some(1_797_485_318_299_670));
            assert_eq!(bo_positions, expected);
        }
    }

    #[rstest]
    fn test_trade_metadata_is_retained_in_rest_and_ws() {
        use crate::http::models::LighterTrades;

        let mut rest: serde_json::Value =
            serde_json::from_str(include_str!("../../test_data/http_recent_trades.json")).unwrap();
        let trade = &mut rest["trades"][0];
        trade["market_kind"] = "bo".into();
        trade["market_symbol"] = "ETH-UPDOWN".into();
        trade["integrator_maker_fee"] = 3.into();
        trade["integrator_taker_fee"] = 5.into();
        trade["integrator_maker_fee_collector_index"] = 723_813.into();
        trade["integrator_taker_fee_collector_index"] = 723_817.into();
        trade["maker_allocated_margin_usdc_before"] = 9_007_199_254_740_993_i64.into();
        trade["maker_allocated_margin_usdc_after"] = 9_007_199_254_740_999_i64.into();
        trade["taker_allocated_margin_usdc_before"] = 11.into();
        trade["taker_allocated_margin_usdc_after"] = 0.into();
        let frame: LighterWsFrame = serde_json::from_value(serde_json::json!({
            "type": "update/account_all_trades",
            "channel": "account_all_trades:7",
            "trades": {"0": [trade]},
        }))
        .unwrap();
        let rest: LighterTrades = serde_json::from_value(rest).unwrap();

        let LighterWsFrame::AccountAllTrades { trades, .. } = frame else {
            panic!("expected account trades update, was {frame:?}");
        };

        let trade = &rest.trades[0];
        assert_eq!(trade.market_kind, Some(Ustr::from("bo")));
        assert_eq!(trade.market_symbol, Some(Ustr::from("ETH-UPDOWN")));
        assert_eq!(trade.integrator_maker_fee, Some(3));
        assert_eq!(trade.integrator_taker_fee, Some(5));
        assert_eq!(trade.integrator_maker_fee_collector_index, Some(723_813));
        assert_eq!(trade.integrator_taker_fee_collector_index, Some(723_817));
        assert_eq!(
            trade.maker_allocated_margin_usdc_before,
            Some(9_007_199_254_740_993)
        );
        assert_eq!(
            trade.maker_allocated_margin_usdc_after,
            Some(9_007_199_254_740_999)
        );
        assert_eq!(trade.taker_allocated_margin_usdc_before, Some(11));
        assert_eq!(trade.taker_allocated_margin_usdc_after, Some(0));
        assert_eq!(trades[&Ustr::from("0")], rest.trades);
    }

    #[rstest]
    fn test_binary_option_position_metadata_is_retained(
        #[values("subscribed", "update")] kind: &str,
    ) {
        let mut value: serde_json::Value =
            serde_json::from_str(WS_ACCOUNT_ALL_POSITIONS_UPDATE).unwrap();
        value["type"] = format!("{kind}/account_all_positions").into();
        value["positions"]["0"]["margin_set_flag"] = 1.into();
        let bo_position = serde_json::json!({
            "4206": {
                "market_id": 4206,
                "sign": -1,
                "size": "100.0000",
                "entry_quote": "51.000000",
                "avg_entry_price": "0.51",
            }
        });
        value["bo_positions"] = bo_position.clone();

        let frame: LighterWsFrame = serde_json::from_value(value).unwrap();
        let (positions, bo_positions) = match &frame {
            LighterWsFrame::AccountAllPositionsSnapshot {
                positions,
                bo_positions,
                ..
            }
            | LighterWsFrame::AccountAllPositions {
                positions,
                bo_positions,
                ..
            } => (positions, bo_positions),
            _ => panic!("expected account positions frame, was {frame:?}"),
        };

        assert_eq!(positions.len(), 1);
        assert_eq!(positions[&Ustr::from("0")].margin_set_flag, Some(1));

        let expected = LighterBinaryOptionPositions::Positions(AHashMap::from([(
            Ustr::from("4206"),
            LighterBinaryOptionPosition {
                market_id: 4206,
                sign: -1,
                size: dec!(100.0000),
                entry_quote: dec!(51.000000),
                avg_entry_price: dec!(0.51),
            },
        )]));

        assert_eq!(bo_positions.as_ref(), Some(&expected));
        let serialized = serde_json::to_value(frame).unwrap();
        assert_eq!(serialized["bo_positions"], bo_position);
        assert_eq!(serialized["positions"]["0"]["margin_set_flag"], 1);
    }

    #[rstest]
    fn test_asset_retains_multiplier_at_source_precision() {
        let mut value: serde_json::Value =
            serde_json::from_str(WS_ACCOUNT_ALL_ASSETS_UPDATE).unwrap();
        value["assets"]["3"]["multiplier"] = "1.0123456789012345678901234567".into();

        let frame: LighterWsFrame = serde_json::from_value(value).unwrap();

        let LighterWsFrame::AccountAllAssets { ref assets, .. } = frame else {
            panic!("expected account assets frame, was {frame:?}");
        };

        assert_eq!(
            assets[&Ustr::from("3")].multiplier,
            Some(dec!(1.0123456789012345678901234567))
        );
        assert_eq!(
            serde_json::to_value(frame).unwrap()["assets"]["3"]["multiplier"],
            "1.0123456789012345678901234567"
        );
    }

    #[rstest]
    #[case::quoted("1899.95", Some(dec!(1899.95)))]
    #[case::empty("", None)]
    fn test_market_stats_retains_quotes_and_rates(
        #[case] ask: &str,
        #[case] expected: Option<Decimal>,
    ) {
        let mut value: serde_json::Value =
            serde_json::from_str(WS_MARKET_STATS_UPDATE_SINGLE).unwrap();
        let stats = &mut value["market_stats"];
        stats["best_ask_price"] = ask.into();
        stats["best_bid_price"] = "1899.94".into();
        stats["base_interest_rate"] = "0.000125".into();
        stats["premium"] = "-0.0009876543210987654321098765".into();

        let frame: LighterWsFrame = serde_json::from_value(value).unwrap();

        let LighterWsFrame::MarketStats {
            market_stats: LighterMarketStatsPayload::One(stats),
            ..
        } = frame
        else {
            panic!("expected single market stats frame, was {frame:?}");
        };

        assert_eq!(stats.best_ask_price, expected);
        assert_eq!(stats.best_bid_price, Some(dec!(1899.94)));
        assert_eq!(stats.base_interest_rate, Some(dec!(0.000125)));
        assert_eq!(stats.premium, Some(dec!(-0.0009876543210987654321098765)));
    }

    #[rstest]
    fn test_account_tx_retains_lifecycle_metadata() {
        let frame: LighterWsFrame = serde_json::from_str(WS_ACCOUNT_TX_METADATA).unwrap();

        let LighterWsFrame::AccountTx { ref txs, .. } = frame else {
            panic!("expected account transaction update, was {frame:?}");
        };

        assert_eq!(txs.len(), 2);
        let tx = &txs[0];
        let legacy = &txs[1];

        assert_eq!(tx.tx_type, Some(17));
        assert_eq!(tx.account_index, Some(7));
        assert_eq!(tx.api_key_index, Some(4));
        assert_eq!(tx.nonce, Some(9));
        assert_eq!(
            tx.info.as_ref().map(SecretString::expose_secret),
            Some(r#"{"Nonce":9}"#)
        );
        assert_eq!(tx.transaction_index, Some(11));
        assert_eq!(
            tx.l1_address.as_deref(),
            Some("0x000000000000000000000000000000000000abcd")
        );
        assert_eq!(tx.expire_at, Some(1_700_000_995_001));
        assert_eq!(tx.block_height, Some(1_500_002));
        assert_eq!(tx.queued_at, Some(1_699_999_990_003));
        assert_eq!(tx.executed_at, Some(0));
        assert_eq!(tx.sequence_index, Some(9_007_199_254_740_993));
        assert_eq!(tx.parent_hash.as_deref(), Some(""));
        assert_eq!(tx.transaction_time, Some(1_700_000_000_005_019));
        assert_eq!(legacy.hash, "def456");
        assert_eq!(legacy.transaction_time, None);
        assert_eq!(legacy.info, None);
        assert_eq!(
            serde_json::to_value(frame).unwrap(),
            serde_json::from_str::<serde_json::Value>(WS_ACCOUNT_TX_METADATA).unwrap()
        );
    }

    #[rstest]
    fn test_account_tx_debug_redacts_signed_info() {
        let mut wire: Value = serde_json::from_str(WS_ACCOUNT_TX_METADATA).unwrap();
        wire["txs"][0]["info"] =
            r#"{"Sig":"sample-schnorr-signature","L1Sig":"sample-ecdsa-signature"}"#.into();
        let frame: LighterWsFrame = serde_json::from_value(wire.clone()).unwrap();
        let serialized = serde_json::to_value(&frame).unwrap();
        let frame_debug = format!("{frame:?}");

        let LighterWsFrame::AccountTx { txs, .. } = frame else {
            panic!("expected account transaction update");
        };

        let message = NautilusWsMessage::AccountTx {
            connection_epoch: 1,
            txs,
        };

        assert_eq!(serialized, wire);

        for debug in [frame_debug, format!("{message:?}")] {
            assert!(debug.contains(REDACTED));
            assert!(!debug.contains("sample-schnorr-signature"));
            assert!(!debug.contains("sample-ecdsa-signature"));
        }
    }

    #[rstest]
    fn test_account_all_positions_frame_deserializes() {
        let frame: LighterWsFrame = serde_json::from_str(WS_ACCOUNT_ALL_POSITIONS_UPDATE).unwrap();
        match frame {
            LighterWsFrame::AccountAllPositions {
                channel,
                positions,
                bo_positions,
                ..
            } => {
                assert_eq!(channel, Ustr::from("account_all_positions:1234"));
                let position = positions.get(&Ustr::from("0")).unwrap();
                assert_eq!(position.market_id, 0);
                assert_eq!(position.position, Decimal::from_str("1.5000").unwrap());
                assert_eq!(position.sign, 1);
                assert_eq!(position.margin_set_flag, None);
                assert_eq!(bo_positions, None);
            }
            _ => panic!("expected account all positions frame, was {frame:?}"),
        }
    }

    #[rstest]
    fn test_account_all_positions_snapshot_frame_deserializes() {
        let mut value: serde_json::Value =
            serde_json::from_str(WS_ACCOUNT_ALL_POSITIONS_UPDATE).unwrap();
        value["type"] = serde_json::json!("subscribed/account_all_positions");
        let frame: LighterWsFrame = serde_json::from_value(value).unwrap();
        match frame {
            LighterWsFrame::AccountAllPositionsSnapshot {
                channel,
                positions,
                bo_positions,
                ..
            } => {
                assert_eq!(channel, Ustr::from("account_all_positions:1234"));
                let position = positions.get(&Ustr::from("0")).unwrap();
                assert_eq!(position.market_id, 0);
                assert_eq!(position.position, Decimal::from_str("1.5000").unwrap());
                assert_eq!(position.sign, 1);
                assert_eq!(position.margin_set_flag, None);
                assert_eq!(bo_positions, None);
            }
            _ => panic!("expected account all positions snapshot, was {frame:?}"),
        }
    }

    #[rstest]
    #[case::absent(None, false)]
    #[case::null(None, true)]
    #[case::zero(Some(0), false)]
    #[case::negative(Some(-1), false)]
    #[case::micros(Some(1_791_406_944_316_056), false)]
    #[case::exact_integer(Some(9_007_199_254_740_993), false)]
    #[case::maximum(Some(i64::MAX), false)]
    fn test_account_transaction_time_round_trip(
        #[values("subscribed", "update")] prefix: &str,
        #[values("positions", "assets")] channel: &str,
        #[case] transaction_time: Option<i64>,
        #[case] explicit_null: bool,
    ) {
        let fixture = match channel {
            "positions" => {
                include_str!("../../test_data/ws_account_all_positions_transaction_time.json")
            }
            "assets" => include_str!("../../test_data/ws_account_all_assets_transaction_time.json"),
            _ => unreachable!(),
        };

        let mut value: Value = serde_json::from_str(fixture).unwrap();
        value["type"] = serde_json::json!(format!("{prefix}/account_all_{channel}"));
        match transaction_time {
            Some(timestamp) => value["transaction_time"] = serde_json::json!(timestamp),
            None if explicit_null => value["transaction_time"] = Value::Null,
            None => {
                value.as_object_mut().unwrap().remove("transaction_time");
            }
        }

        let text = value.to_string();

        for frame in [
            serde_json::from_str::<LighterWsFrame>(&text).unwrap(),
            serde_json::from_value(value).unwrap(),
        ] {
            let preserved = match &frame {
                LighterWsFrame::AccountAllPositionsSnapshot {
                    transaction_time, ..
                }
                | LighterWsFrame::AccountAllPositions {
                    transaction_time, ..
                }
                | LighterWsFrame::AccountAllAssets {
                    transaction_time, ..
                } => *transaction_time,
                _ => panic!("expected account position or asset frame"),
            };

            let serialized = serde_json::to_value(&frame).unwrap();

            assert_eq!(preserved, transaction_time);
            assert_eq!(
                serialized.get("transaction_time"),
                transaction_time
                    .map(|timestamp| serde_json::json!(timestamp))
                    .as_ref(),
            );
            assert_eq!(
                serde_json::from_value::<LighterWsFrame>(serialized).unwrap(),
                frame
            );
        }
    }

    #[rstest]
    fn test_height_frame_deserializes() {
        let frame: LighterWsFrame = serde_json::from_str(WS_HEIGHT_UPDATE).unwrap();
        match frame {
            LighterWsFrame::Height {
                channel,
                height,
                timestamp,
            } => {
                assert_eq!(channel, Ustr::from("height"));
                assert_eq!(height, 227_535_532);
                assert_eq!(timestamp, 1_774_883_844_933);
            }
            _ => panic!("expected height frame"),
        }
    }

    #[rstest]
    fn test_height_subscribed_frame_deserializes() {
        let mut payload: serde_json::Value = serde_json::from_str(WS_HEIGHT_UPDATE).unwrap();
        payload["type"] = serde_json::json!("subscribed/height");

        let frame: LighterWsFrame = serde_json::from_value(payload).unwrap();

        assert!(matches!(frame, LighterWsFrame::Height { .. }));
    }

    #[rstest]
    fn test_candle_channel_subscription_channel_uses_slash() {
        let channel = LighterWsChannel::Candle {
            market_index: 0,
            resolution: LighterCandleResolution::OneMinute,
        };

        assert_eq!(channel.subscription_channel(), "candle/0/1m");
    }

    #[rstest]
    fn test_candle_channel_topic_key_uses_colon() {
        let channel = LighterWsChannel::Candle {
            market_index: 7,
            resolution: LighterCandleResolution::FiveMinute,
        };

        assert_eq!(channel.topic_key(), "candle:7:5m");
    }

    #[rstest]
    fn test_candle_channel_does_not_require_auth() {
        let channel = LighterWsChannel::Candle {
            market_index: 0,
            resolution: LighterCandleResolution::OneMinute,
        };

        assert!(!channel.requires_auth());
    }

    #[rstest]
    fn test_candle_snapshot_frame_deserializes() {
        let frame: LighterWsFrame = serde_json::from_str(WS_CANDLE_SUBSCRIBED).unwrap();
        match frame {
            LighterWsFrame::CandleSnapshot {
                channel,
                candles,
                timestamp,
            } => {
                assert_eq!(channel, Ustr::from("candle:0:1m"));
                assert_eq!(timestamp, 1_778_821_471_842);
                assert_eq!(candles.len(), 1);
                let candle = &candles[0];
                assert_eq!(candle.t, 1_778_821_440_000);
                assert_eq!(candle.o, Decimal::from_str("2264.2").unwrap());
                assert_eq!(candle.h, Decimal::from_str("2264.34").unwrap());
                assert_eq!(candle.l, Decimal::from_str("2263.36").unwrap());
                assert_eq!(candle.c, Decimal::from_str("2263.97").unwrap());
                let arbitrary_precision =
                    serde_json::from_str::<serde_json::Number>("79228162514264337593543950335")
                        .unwrap()
                        .to_string()
                        == "79228162514264337593543950335";

                let (volume, quote_volume) = if arbitrary_precision {
                    ("13.223699999999997", "29934.600011999984")
                } else {
                    ("13.2237", "29934.60001199998")
                };

                assert_eq!(candle.v, Decimal::from_str_exact(volume).unwrap());
                assert_eq!(
                    candle.quote_volume,
                    Decimal::from_str_exact(quote_volume).unwrap()
                );
                assert_eq!(candle.i, 19_993_571_166);
            }
            _ => panic!("expected candle snapshot frame"),
        }
    }

    #[rstest]
    fn test_candle_update_frame_deserializes() {
        let frame: LighterWsFrame = serde_json::from_str(WS_CANDLE_UPDATE).unwrap();
        match frame {
            LighterWsFrame::Candle {
                channel,
                candles,
                timestamp,
            } => {
                assert_eq!(channel, Ustr::from("candle:0:1m"));
                assert_eq!(timestamp, 1_778_821_473_331);
                assert_eq!(candles.len(), 1);
                assert_eq!(candles[0].t, 1_778_821_440_000);
                assert_eq!(candles[0].c, Decimal::from_str("2263.89").unwrap());
            }
            _ => panic!("expected candle update frame"),
        }
    }

    #[rstest]
    #[case(0)]
    #[case(7350)]
    #[case(u64::MAX)]
    fn shutdown_notification_parses_deadline(#[case] close_in_ms: u64) {
        let frame: LighterWsFrame = serde_json::from_value(
            serde_json::json!({"type":"shutdown", "close_in_ms":close_in_ms}),
        )
        .unwrap();

        match frame {
            LighterWsFrame::Shutdown {
                close_in_ms: actual,
            } => assert_eq!(actual, close_in_ms),
            other => panic!("expected shutdown, was {other:?}"),
        }
    }

    #[rstest]
    #[case(serde_json::json!({"type":"shutdown"}))]
    #[case(serde_json::json!({"type":"shutdown", "close_in_ms":-1}))]
    #[case(serde_json::json!({"type":"shutdown", "close_in_ms":"7350"}))]
    fn shutdown_notification_rejects_invalid_deadline(#[case] frame: serde_json::Value) {
        assert!(serde_json::from_value::<LighterWsFrame>(frame).is_err());
    }

    #[rstest]
    fn test_account_orders_frame_keeps_siblings_of_unfamiliar_classifications() {
        let mut payload: serde_json::Value =
            serde_json::from_str(WS_ACCOUNT_ORDERS_UPDATE).unwrap();
        let mut unfamiliar = payload["orders"]["0"][0].clone();
        unfamiliar["order_id"] = serde_json::json!("900");
        unfamiliar["order_index"] = serde_json::json!(900);
        unfamiliar["type"] = serde_json::json!("future-type");
        unfamiliar["time_in_force"] = serde_json::json!("future-tif");
        unfamiliar["status"] = serde_json::json!("future-status");
        unfamiliar["trigger_status"] = serde_json::json!("future-trigger");
        payload["orders"]["0"]
            .as_array_mut()
            .unwrap()
            .insert(0, unfamiliar);
        let healthy: LighterWsFrame = serde_json::from_str(WS_ACCOUNT_ORDERS_UPDATE).unwrap();

        let LighterWsFrame::AccountOrders {
            orders: healthy, ..
        } = healthy
        else {
            panic!("expected account orders frame");
        };

        let frame: LighterWsFrame = serde_json::from_value(payload).unwrap();

        let LighterWsFrame::AccountOrders { orders, .. } = frame else {
            panic!("expected account orders frame");
        };

        let orders = &orders[&Ustr::from("0")];
        assert_eq!(orders.len(), 2);
        assert_eq!(orders[0].order_id, "900");
        assert_eq!(orders[0].order_type, LighterOrderKind::Other);
        assert_eq!(orders[0].time_in_force, LighterOrderTimeInForce::Unknown);
        assert_eq!(orders[0].status, LighterOrderStatus::Unknown);
        assert_eq!(orders[0].trigger_status, LighterTriggerStatus::Unknown);
        assert_eq!(orders[1], healthy[&Ustr::from("0")][0]);
    }

    #[rstest]
    fn test_account_all_trades_frame_keeps_fill_data_of_unfamiliar_trade_type() {
        let mut payload: serde_json::Value =
            serde_json::from_str(WS_ACCOUNT_ALL_TRADES_UPDATE).unwrap();
        let mut unfamiliar = payload["trades"]["0"][0].clone();
        unfamiliar["trade_id"] = serde_json::json!(900);
        unfamiliar["trade_id_str"] = serde_json::json!("900");
        unfamiliar["type"] = serde_json::json!("future-trade");
        payload["trades"]["0"]
            .as_array_mut()
            .unwrap()
            .insert(0, unfamiliar);
        let healthy: LighterWsFrame = serde_json::from_str(WS_ACCOUNT_ALL_TRADES_UPDATE).unwrap();

        let LighterWsFrame::AccountAllTrades {
            trades: healthy, ..
        } = healthy
        else {
            panic!("expected account all trades frame");
        };

        let healthy = &healthy[&Ustr::from("0")][0];
        let mut expected = healthy.clone();
        expected.trade_id = 900;
        expected.trade_id_str = Some("900".to_string());
        expected.trade_type = LighterTradeType::Other;

        let frame: LighterWsFrame = serde_json::from_value(payload).unwrap();

        let LighterWsFrame::AccountAllTrades { trades, .. } = frame else {
            panic!("expected account all trades frame");
        };

        let trades = &trades[&Ustr::from("0")];
        assert_eq!(trades.len(), 2);
        assert_eq!(trades[0], expected);
        assert_eq!(&trades[1], healthy);
    }
}
