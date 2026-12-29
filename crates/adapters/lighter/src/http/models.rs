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

//! Request and response payload definitions for Lighter REST endpoints.

use std::{collections::BTreeMap, str::FromStr};

use nautilus_core::serialization::{
    deserialize_decimal, deserialize_decimal_from_str, deserialize_decimal_or_zero,
    deserialize_decimal_token, deserialize_optional_decimal, deserialize_optional_decimal_from_str,
    deserialize_optional_decimal_token,
};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize, Serializer, de};
use ustr::Ustr;
use zeroize::ZeroizeOnDrop;

use crate::{
    common::enums::{
        LighterCandleResolution, LighterFundingResolution, LighterMarketStatus, LighterOrderKind,
        LighterOrderSide, LighterOrderStatus, LighterOrderTimeInForce, LighterPositionMarginMode,
        LighterProductType, LighterTradeType, LighterTriggerStatus, LighterTxStatus,
    },
    http::query::LighterEventKind,
};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LighterResultCode {
    pub code: i32,
    pub message: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct LighterApiKeys {
    pub code: i32,
    pub message: Option<String>,
    pub api_keys: Vec<LighterApiKey>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct LighterApiKey {
    pub account_index: i64,
    pub api_key_index: u8,
    pub key_type: Option<u8>,
    pub public_key: String,
}

/// Response payload of `GET /api/v1/nextNonce`.
///
/// The venue reports the next sequence number it expects on `sendTx` for the
/// `(account_index, api_key_index)` pair. Pass this to
/// [`crate::signing::nonce::NonceManager::refresh`] before the first signed
/// transaction.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LighterNextNonce {
    pub code: i32,
    pub message: Option<String>,
    pub nonce: i64,
}

/// Response payload of `GET /api/v1/tx`.
///
/// `queued_at` and `executed_at` use milliseconds. `transaction_time` uses microseconds.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LighterTx {
    pub code: i32,
    pub message: Option<String>,
    pub hash: String,
    #[serde(rename = "type")]
    pub tx_type: u8,
    pub info: String,
    pub event_info: String,
    pub status: LighterTxStatus,
    pub account_index: i64,
    pub nonce: i64,
    pub api_key_index: u8,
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
    #[serde(
        default,
        deserialize_with = "deserialize_tx_metadata",
        skip_serializing_if = "Option::is_none"
    )]
    pub committed_at: Option<i64>,
    #[serde(
        default,
        deserialize_with = "deserialize_tx_metadata",
        skip_serializing_if = "Option::is_none"
    )]
    pub verified_at: Option<i64>,
}

/// Shares held on one side of a binary options market.
///
/// A sign of `1` represents Yes, and `-1` represents No.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LighterBinaryOptionPosition {
    pub market_id: i64,
    #[serde(deserialize_with = "deserialize_binary_option_sign")]
    pub sign: i8,
    #[serde(deserialize_with = "deserialize_decimal_from_str")]
    pub size: Decimal,
    #[serde(deserialize_with = "deserialize_decimal_from_str")]
    pub entry_quote: Decimal,
    #[serde(deserialize_with = "deserialize_decimal_from_str")]
    pub avg_entry_price: Decimal,
}

fn deserialize_binary_option_sign<'de, D>(deserializer: D) -> Result<i8, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let sign = i8::deserialize(deserializer)?;
    match sign {
        -1 | 1 => Ok(sign),
        _ => Err(de::Error::invalid_value(
            de::Unexpected::Signed(i64::from(sign)),
            &"-1 or 1",
        )),
    }
}

/// Binary options positions decoded from an account payload.
///
/// An invalid payload produces `Malformed` with the entire field value.
/// A null collection is invalid. A null single-market position decodes as `Positions(None)`.
/// An absent field produces `None` on the containing account model.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum LighterBinaryOptionPositions<T> {
    Positions(T),
    Malformed(serde_json::Value),
}

impl<T> LighterBinaryOptionPositions<T> {
    pub(crate) fn deserialize_present<'de, D>(deserializer: D) -> Result<Option<Self>, D::Error>
    where
        T: Deserialize<'de>,
        D: serde::Deserializer<'de>,
    {
        Self::deserialize(deserializer).map(Some)
    }
}

/// One account row from `GET /api/v1/account`.
///
/// Exposes account identity, status, and optional binary options positions.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ZeroizeOnDrop)]
pub struct LighterAccountDetail {
    pub account_index: u64,
    pub account_type: u8,
    pub status: i32,
    pub l1_address: String,
    #[zeroize(skip)]
    #[serde(
        default,
        deserialize_with = "LighterBinaryOptionPositions::deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub bo_positions: Option<LighterBinaryOptionPositions<Vec<LighterBinaryOptionPosition>>>,
}

/// Response payload of `GET /api/v1/account`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LighterAccountsResponse {
    pub code: i32,
    pub message: Option<String>,
    pub total: i64,
    #[serde(default, deserialize_with = "deserialize_null_vec")]
    pub accounts: Vec<LighterAccountDetail>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

/// Response payload of `GET /api/v1/getMakerOnlyApiKeys`.
///
/// Lighter restricts maker-only keys to the 0ms speed-bump lane (`PostOnly`
/// creates, modifies on ALO orders, cancel / cancel-all). Any tx kind outside
/// that allowlist - for example `ApproveIntegrator` (`tx_type` 45) - is rejected
/// with venue code `62007`. The adapter pre-flights this endpoint before
/// submitting the integrator auto-approval so it can skip the doomed tx with
/// a clear log line instead of swallowing the misleading 62007.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LighterMakerOnlyApiKeys {
    pub code: i32,
    pub message: Option<String>,
    #[serde(default)]
    pub api_key_indexes: Vec<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LighterSendTxRequest {
    pub tx_type: u8,
    pub tx_info: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub price_protection: Option<bool>,
}

impl LighterSendTxRequest {
    #[must_use]
    pub fn new(tx_type: u8, tx_info: impl Into<String>) -> Self {
        Self {
            tx_type,
            tx_info: tx_info.into(),
            price_protection: None,
        }
    }

    #[must_use]
    pub const fn with_price_protection(mut self, price_protection: bool) -> Self {
        self.price_protection = Some(price_protection);
        self
    }

    pub(crate) fn form_fields(&self) -> Vec<(&'static str, String)> {
        let mut fields = vec![
            ("tx_type", self.tx_type.to_string()),
            ("tx_info", self.tx_info.clone()),
        ];

        if let Some(price_protection) = self.price_protection {
            fields.push(("price_protection", price_protection.to_string()));
        }

        fields
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LighterSendTxBatchRequest {
    pub tx_types: String,
    pub tx_infos: String,
}

impl LighterSendTxBatchRequest {
    #[must_use]
    pub fn new(tx_types: impl Into<String>, tx_infos: impl Into<String>) -> Self {
        Self {
            tx_types: tx_types.into(),
            tx_infos: tx_infos.into(),
        }
    }

    pub(crate) fn form_fields(&self) -> Vec<(&'static str, String)> {
        vec![
            ("tx_types", self.tx_types.clone()),
            ("tx_infos", self.tx_infos.clone()),
        ]
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LighterSendTxResponse {
    pub code: i32,
    pub message: Option<String>,
    pub tx_hash: String,
    pub predicted_execution_time_ms: i64,
    pub volume_quota_remaining: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remaining_send_tx: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LighterSendTxBatchResponse {
    pub code: i32,
    pub message: Option<String>,
    #[serde(default, deserialize_with = "deserialize_null_vec")]
    pub tx_hash: Vec<String>,
    pub predicted_execution_time_ms: i64,
    pub volume_quota_remaining: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remaining_send_tx: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LighterOrderBooks {
    pub code: i32,
    pub message: Option<String>,
    #[serde(default, deserialize_with = "deserialize_null_vec")]
    pub order_books: Vec<LighterOrderBook>,
}

/// Market metadata shared by discovery and order book details.
///
/// Perpetual details retain open interest on [`LighterPerpOrderBookDetail`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LighterOrderBook {
    pub symbol: Ustr,
    pub market_id: i64,
    pub market_type: LighterProductType,
    pub base_asset_id: i16,
    pub quote_asset_id: i16,
    pub status: LighterMarketStatus,
    #[serde(deserialize_with = "deserialize_decimal_from_str")]
    pub taker_fee: Decimal,
    #[serde(deserialize_with = "deserialize_decimal_from_str")]
    pub maker_fee: Decimal,
    #[serde(deserialize_with = "deserialize_decimal_from_str")]
    pub liquidation_fee: Decimal,
    #[serde(deserialize_with = "deserialize_decimal_from_str")]
    pub min_base_amount: Decimal,
    #[serde(deserialize_with = "deserialize_decimal_from_str")]
    pub min_quote_amount: Decimal,
    #[serde(deserialize_with = "deserialize_decimal_from_str")]
    pub order_quote_limit: Decimal,
    pub supported_size_decimals: u8,
    pub supported_price_decimals: u8,
    pub supported_quote_decimals: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_price: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_timestamp: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fee_collector_account_index: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_frozen: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_maker_fee_enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_taker_fee_enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub market_deployer: Option<String>,
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_from_str",
        skip_serializing_if = "Option::is_none"
    )]
    pub multiplier: Option<Decimal>,
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_from_str",
        skip_serializing_if = "Option::is_none"
    )]
    pub open_interest: Option<Decimal>,
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_from_str",
        skip_serializing_if = "Option::is_none"
    )]
    pub open_interest_limit: Option<Decimal>,
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_from_str",
        skip_serializing_if = "Option::is_none"
    )]
    pub open_interest_usd: Option<Decimal>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub operator_account_index: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outcome: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub settlement_cap: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub settlement_price: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub settlement_type: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_timestamp: Option<i64>,
}

/// A page of binary options events returned by `GET /api/v1/events`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LighterEvents {
    pub code: i32,
    pub message: Option<String>,
    /// Cursor for the next page. Zero or absence marks the final page.
    pub next_cursor: Option<i64>,
    #[serde(default, deserialize_with = "deserialize_null_vec")]
    pub events: Vec<LighterEvent>,
}

/// An event and the binary options books that trade on its outcomes.
///
/// `created_at`, `start_at`, and `end_at` are Unix milliseconds.
/// `metadata` carries deployer-specific keys and nested values.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LighterEvent {
    pub event_id: i64,
    pub title: String,
    pub description: String,
    pub creator_account_index: i64,
    pub created_at: i64,
    pub tag: String,
    pub event_kind: LighterEventKind,
    pub recurrence_period_seconds: u64,
    pub start_at: i64,
    pub end_at: i64,
    pub metadata: serde_json::Value,
    #[serde(default, deserialize_with = "deserialize_null_vec")]
    pub order_books: Vec<LighterBinaryOptionBook>,
    #[serde(deserialize_with = "deserialize_decimal_token")]
    pub lifetime_quote_token_volume: Decimal,
}

impl LighterEvent {
    pub(crate) fn active_taker_delay_ms(&self) -> Option<u64> {
        parse_taker_delay_ms(&self.metadata)
    }
}

/// Parses the active operator-configured taker delay in milliseconds from Lighter
/// event metadata (`DelayMsOptions` and `ActiveDelay`).
///
/// See <https://docs.lighter.xyz/developers/binary-options/deploy-events#taker-delay>.
pub(crate) fn parse_taker_delay_ms(metadata: &serde_json::Value) -> Option<u64> {
    let active = metadata.get("ActiveDelay")?.as_str()?;
    if active.is_empty() {
        return None;
    }

    metadata
        .get("DelayMsOptions")?
        .as_object()?
        .get(active)?
        .as_u64()
}

/// Trading configuration and statistics for an outcome book.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LighterBinaryOptionBook {
    #[serde(flatten)]
    pub order_book: LighterOrderBook,
    pub size_decimals: u8,
    pub price_decimals: u8,
    pub stats: LighterBinaryOptionMarketStats,
}

/// Statistics shared by event books and the `bo_market_stats` stream.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LighterBinaryOptionMarketStats {
    pub symbol: Ustr,
    pub market_id: i64,
    #[serde(default, deserialize_with = "deserialize_optional_decimal_from_str")]
    pub mid_price: Option<Decimal>,
    #[serde(default, deserialize_with = "deserialize_optional_decimal_from_str")]
    pub best_ask_price: Option<Decimal>,
    #[serde(default, deserialize_with = "deserialize_optional_decimal_from_str")]
    pub best_bid_price: Option<Decimal>,
    #[serde(deserialize_with = "deserialize_decimal_from_str")]
    pub last_trade_price: Decimal,
    #[serde(deserialize_with = "deserialize_decimal_token")]
    pub daily_base_token_volume: Decimal,
    #[serde(deserialize_with = "deserialize_decimal_token")]
    pub daily_quote_token_volume: Decimal,
    #[serde(deserialize_with = "deserialize_decimal_token")]
    pub daily_price_low: Decimal,
    #[serde(deserialize_with = "deserialize_decimal_token")]
    pub daily_price_high: Decimal,
    #[serde(deserialize_with = "deserialize_decimal_token")]
    pub daily_price_change: Decimal,
    #[serde(deserialize_with = "deserialize_decimal_token")]
    pub lifetime_quote_token_volume: Decimal,
    #[serde(default, deserialize_with = "deserialize_optional_decimal_token")]
    pub lifetime_base_token_volume: Option<Decimal>,
    #[serde(deserialize_with = "deserialize_decimal_from_str")]
    pub open_interest: Decimal,
    pub status: LighterMarketStatus,
    pub outcome: i32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LighterOrderBookDetails {
    pub code: i32,
    pub message: Option<String>,
    #[serde(default, deserialize_with = "deserialize_null_vec")]
    pub order_book_details: Vec<LighterPerpOrderBookDetail>,
    #[serde(default, deserialize_with = "deserialize_null_vec")]
    pub spot_order_book_details: Vec<LighterSpotOrderBookDetail>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LighterPerpOrderBookDetail {
    #[serde(flatten, serialize_with = "serialize_perp_order_book")]
    pub order_book: LighterOrderBook,
    pub size_decimals: u8,
    pub price_decimals: u8,
    pub quote_multiplier: i64,
    pub default_initial_margin_fraction: u16,
    pub min_initial_margin_fraction: u16,
    pub maintenance_margin_fraction: u16,
    pub closeout_margin_fraction: u16,
    #[serde(deserialize_with = "deserialize_decimal")]
    pub last_trade_price: Decimal,
    pub daily_trades_count: i64,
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
    #[serde(deserialize_with = "deserialize_decimal")]
    pub open_interest: Decimal,
    #[serde(deserialize_with = "deserialize_decimal_btree_map")]
    pub daily_chart: BTreeMap<String, Decimal>,
    pub market_config: LighterMarketConfig,
    pub strategy_index: u8,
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
    pub funding_clamp_big: Option<Decimal>,
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_from_str",
        skip_serializing_if = "Option::is_none"
    )]
    pub funding_clamp_small: Option<Decimal>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub funding_premium_multiplier: Option<u16>,
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_from_str",
        skip_serializing_if = "Option::is_none"
    )]
    pub index_price: Option<Decimal>,
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_from_str",
        skip_serializing_if = "Option::is_none"
    )]
    pub mark_price: Option<Decimal>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub market_flags: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LighterSpotOrderBookDetail {
    #[serde(flatten)]
    pub order_book: LighterOrderBook,
    pub size_decimals: u8,
    pub price_decimals: u8,
    #[serde(deserialize_with = "deserialize_decimal")]
    pub last_trade_price: Decimal,
    pub daily_trades_count: i64,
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
    #[serde(deserialize_with = "deserialize_decimal_btree_map")]
    pub daily_chart: BTreeMap<String, Decimal>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LighterMarketConfig {
    pub market_margin_mode: LighterPositionMarginMode,
    pub insurance_fund_account_index: i64,
    pub liquidation_mode: i32,
    pub force_reduce_only: bool,
    pub trading_hours: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub funding_fee_discounts_enabled: Option<bool>,
    pub hidden: bool,
    pub rfq_enabled: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LighterOrderBookOrders {
    pub code: i32,
    pub message: Option<String>,
    pub total_asks: i64,
    #[serde(default, deserialize_with = "deserialize_null_vec")]
    pub asks: Vec<LighterSimpleOrder>,
    pub total_bids: i64,
    #[serde(default, deserialize_with = "deserialize_null_vec")]
    pub bids: Vec<LighterSimpleOrder>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LighterSimpleOrder {
    pub order_index: i64,
    pub order_id: String,
    pub owner_account_index: i64,
    #[serde(deserialize_with = "deserialize_decimal_from_str")]
    pub initial_base_amount: Decimal,
    #[serde(deserialize_with = "deserialize_decimal_from_str")]
    pub remaining_base_amount: Decimal,
    #[serde(deserialize_with = "deserialize_decimal_from_str")]
    pub price: Decimal,
    pub order_expiry: i64,
    pub transaction_time: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LighterOrderBookDepth {
    pub code: i32,
    pub message: Option<String>,
    #[serde(default, deserialize_with = "deserialize_null_vec")]
    pub asks: Vec<LighterPriceLevel>,
    #[serde(default, deserialize_with = "deserialize_null_vec")]
    pub bids: Vec<LighterPriceLevel>,
    pub offset: i64,
    pub nonce: i64,
}

/// A single book level returned by the order-book REST snapshot and the
/// WebSocket ticker / `order_book` / `order_book_depth` frames.
///
/// Lighter sends empty strings on the bid or ask side of a ticker frame when
/// that side currently has no resting orders; [`deserialize_decimal_or_zero`]
/// maps those to [`Decimal::ZERO`]. Downstream parsers must treat a
/// zero-priced (or zero-sized) level as an uninhabited side, not a literal
/// zero quote.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LighterPriceLevel {
    #[serde(deserialize_with = "deserialize_decimal_or_zero")]
    pub price: Decimal,
    #[serde(deserialize_with = "deserialize_decimal_or_zero")]
    pub size: Decimal,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LighterTrades {
    pub code: i32,
    pub message: Option<String>,
    pub next_cursor: Option<String>,
    #[serde(default, deserialize_with = "deserialize_null_vec")]
    pub trades: Vec<LighterTrade>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LighterCandles {
    pub code: i32,
    pub message: Option<String>,
    #[serde(rename = "r")]
    pub resolution: LighterCandleResolution,
    #[serde(rename = "c", default, deserialize_with = "deserialize_null_vec")]
    pub candles: Vec<LighterCandle>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LighterCandle {
    #[serde(rename = "t")]
    pub timestamp: i64,
    #[serde(rename = "o", default, deserialize_with = "deserialize_decimal")]
    pub open: Decimal,
    #[serde(rename = "h", default, deserialize_with = "deserialize_decimal")]
    pub high: Decimal,
    #[serde(rename = "l", default, deserialize_with = "deserialize_decimal")]
    pub low: Decimal,
    #[serde(rename = "c", default, deserialize_with = "deserialize_decimal")]
    pub close: Decimal,
    #[serde(rename = "v", default, deserialize_with = "deserialize_decimal")]
    pub volume_base: Decimal,
    #[serde(rename = "V", default, deserialize_with = "deserialize_decimal")]
    pub volume_quote: Decimal,
    #[serde(rename = "i")]
    pub last_trade_id: i64,
    #[serde(
        rename = "O",
        default,
        deserialize_with = "deserialize_optional_decimal_token",
        skip_serializing_if = "Option::is_none"
    )]
    pub unadjusted_open: Option<Decimal>,
    #[serde(
        rename = "H",
        default,
        deserialize_with = "deserialize_optional_decimal_token",
        skip_serializing_if = "Option::is_none"
    )]
    pub unadjusted_high: Option<Decimal>,
    #[serde(
        rename = "L",
        default,
        deserialize_with = "deserialize_optional_decimal_token",
        skip_serializing_if = "Option::is_none"
    )]
    pub unadjusted_low: Option<Decimal>,
    #[serde(
        rename = "C",
        default,
        deserialize_with = "deserialize_optional_decimal_token",
        skip_serializing_if = "Option::is_none"
    )]
    pub unadjusted_close: Option<Decimal>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LighterFundings {
    pub code: i32,
    pub message: Option<String>,
    pub resolution: LighterFundingResolution,
    #[serde(default, deserialize_with = "deserialize_null_vec")]
    pub fundings: Vec<LighterFunding>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LighterFunding {
    pub timestamp: i64,
    #[serde(deserialize_with = "deserialize_decimal")]
    pub value: Decimal,
    #[serde(deserialize_with = "deserialize_decimal")]
    pub rate: Decimal,
    pub direction: LighterFundingDirection,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LighterFundingDirection {
    Long,
    Short,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LighterTrade {
    pub trade_id: i64,
    pub trade_id_str: Option<String>,
    pub tx_hash: String,
    #[serde(rename = "type")]
    pub trade_type: LighterTradeType,
    pub market_id: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub market_kind: Option<Ustr>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub market_symbol: Option<Ustr>,
    #[serde(deserialize_with = "deserialize_decimal_from_str")]
    pub size: Decimal,
    #[serde(deserialize_with = "deserialize_decimal_from_str")]
    pub price: Decimal,
    #[serde(deserialize_with = "deserialize_decimal_from_str")]
    pub usd_amount: Decimal,
    pub ask_id: i64,
    pub ask_id_str: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ask_order_version: Option<u64>,
    pub bid_id: i64,
    pub bid_id_str: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bid_order_version: Option<u64>,
    pub ask_client_id: i64,
    pub ask_client_id_str: Option<String>,
    pub bid_client_id: i64,
    pub bid_client_id_str: Option<String>,
    pub ask_account_id: i64,
    pub bid_account_id: i64,
    pub is_maker_ask: bool,
    pub block_height: i64,
    pub timestamp: i64,
    pub taker_fee: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub integrator_taker_fee: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub integrator_taker_fee_collector_index: Option<i64>,
    #[serde(default, deserialize_with = "deserialize_optional_decimal")]
    pub taker_position_size_before: Option<Decimal>,
    #[serde(default, deserialize_with = "deserialize_optional_decimal")]
    pub taker_entry_quote_before: Option<Decimal>,
    pub taker_initial_margin_fraction_before: Option<u16>,
    pub taker_position_sign_changed: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub taker_allocated_margin_usdc_before: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub taker_allocated_margin_usdc_after: Option<i64>,
    pub maker_fee: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub integrator_maker_fee: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub integrator_maker_fee_collector_index: Option<i64>,
    #[serde(default, deserialize_with = "deserialize_optional_decimal")]
    pub maker_position_size_before: Option<Decimal>,
    #[serde(default, deserialize_with = "deserialize_optional_decimal")]
    pub maker_entry_quote_before: Option<Decimal>,
    pub maker_initial_margin_fraction_before: Option<u16>,
    pub maker_position_sign_changed: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub maker_allocated_margin_usdc_before: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub maker_allocated_margin_usdc_after: Option<i64>,
    pub transaction_time: i64,
    #[serde(default, deserialize_with = "deserialize_optional_decimal")]
    pub ask_account_pnl: Option<Decimal>,
    #[serde(default, deserialize_with = "deserialize_optional_decimal")]
    pub bid_account_pnl: Option<Decimal>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LighterOrders {
    pub code: i32,
    pub message: Option<String>,
    pub next_cursor: Option<String>,
    #[serde(default, deserialize_with = "deserialize_null_vec")]
    pub orders: Vec<LighterOrder>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LighterOrder {
    pub order_index: i64,
    pub client_order_index: i64,
    pub order_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_version: Option<u64>,
    pub client_order_id: String,
    pub market_index: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub market_kind: Option<Ustr>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub market_symbol: Option<Ustr>,
    pub owner_account_index: i64,
    #[serde(deserialize_with = "deserialize_decimal_from_str")]
    pub initial_base_amount: Decimal,
    #[serde(deserialize_with = "deserialize_decimal_from_str")]
    pub price: Decimal,
    pub nonce: i64,
    #[serde(deserialize_with = "deserialize_decimal_from_str")]
    pub remaining_base_amount: Decimal,
    pub is_ask: bool,
    pub base_size: i64,
    pub base_price: i32,
    #[serde(deserialize_with = "deserialize_decimal_from_str")]
    pub filled_base_amount: Decimal,
    #[serde(deserialize_with = "deserialize_decimal_from_str")]
    pub filled_quote_amount: Decimal,
    #[serde(default, deserialize_with = "deserialize_order_side")]
    pub side: Option<LighterOrderSide>,
    #[serde(rename = "type")]
    pub order_type: LighterOrderKind,
    pub time_in_force: LighterOrderTimeInForce,
    pub reduce_only: bool,
    // Lighter sends an empty string when no trigger price is set.
    #[serde(deserialize_with = "deserialize_decimal_or_zero")]
    pub trigger_price: Decimal,
    pub order_expiry: i64,
    pub status: LighterOrderStatus,
    pub trigger_status: LighterTriggerStatus,
    pub trigger_time: i64,
    pub parent_order_index: i64,
    pub parent_order_id: String,
    pub to_trigger_order_id_0: String,
    pub to_trigger_order_id_1: String,
    pub to_cancel_order_id_0: String,
    pub integrator_fee_collector_index: String,
    #[serde(deserialize_with = "deserialize_decimal_or_zero")]
    pub integrator_taker_fee: Decimal,
    #[serde(deserialize_with = "deserialize_decimal_or_zero")]
    pub integrator_maker_fee: Decimal,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_flags: Option<i64>,
    pub block_height: i64,
    pub timestamp: i64,
    pub created_at: i64,
    pub updated_at: i64,
    pub transaction_time: i64,
}

// Invalid metadata must not discard a receipt used for execution recovery
pub(crate) fn deserialize_tx_metadata<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::de::DeserializeOwned,
{
    Ok(T::deserialize(serde_json::Value::deserialize(deserializer)?).ok())
}

fn serialize_perp_order_book<S>(
    order_book: &LighterOrderBook,
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    // The perp detail owns the flattened open_interest key
    if order_book.open_interest.is_none() {
        return order_book.serialize(serializer);
    }

    LighterOrderBook {
        open_interest: None,
        ..order_book.clone()
    }
    .serialize(serializer)
}

#[derive(Deserialize)]
struct DecimalFromAny(#[serde(deserialize_with = "deserialize_decimal")] Decimal);

fn deserialize_decimal_btree_map<'de, D>(
    deserializer: D,
) -> Result<BTreeMap<String, Decimal>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    BTreeMap::<String, DecimalFromAny>::deserialize(deserializer).map(|values| {
        values
            .into_iter()
            .map(|(key, decimal)| (key, decimal.0))
            .collect()
    })
}

fn deserialize_null_vec<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<Vec<T>>::deserialize(deserializer).map(Option::unwrap_or_default)
}

fn deserialize_order_side<'de, D>(deserializer: D) -> Result<Option<LighterOrderSide>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<String>::deserialize(deserializer)?;
    match value.as_deref() {
        None | Some("") => Ok(None),
        Some(s) => LighterOrderSide::from_str(s)
            .map(Some)
            .map_err(|_| de::Error::unknown_variant(s, &["buy", "sell", ""])),
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;
    use rust_decimal_macros::dec;

    use super::*;

    const HTTP_ORDER_BOOK_DETAILS: &str =
        include_str!("../../test_data/http_order_book_details.json");
    const HTTP_ORDER_BOOK_DETAILS_WIDENED_IDS: &str =
        include_str!("../../test_data/http_order_book_details_widened_ids.json");
    const HTTP_RECENT_TRADES: &str = include_str!("../../test_data/http_recent_trades.json");
    const HTTP_RECENT_TRADES_MISSING: &str =
        include_str!("../../test_data/http_recent_trades_missing.json");
    const HTTP_RECENT_TRADES_NULL: &str =
        include_str!("../../test_data/http_recent_trades_null.json");
    const HTTP_ORDER_BOOKS: &str = include_str!("../../test_data/http_order_books.json");
    const HTTP_ORDER_BOOKS_WIDENED_IDS: &str =
        include_str!("../../test_data/http_order_books_widened_ids.json");
    const HTTP_ORDER_BOOK_ORDERS: &str =
        include_str!("../../test_data/http_order_book_orders.json");
    const HTTP_ORDER_BOOK_DEPTH: &str = include_str!("../../test_data/http_order_book_depth.json");
    const HTTP_ORDER_BOOK_DEPTH_NULL: &str =
        include_str!("../../test_data/http_order_book_depth_null.json");
    const HTTP_ORDERS: &str = include_str!("../../test_data/http_orders.json");
    const HTTP_CANDLES: &str = include_str!("../../test_data/http_candles.json");
    const HTTP_CANDLES_UNADJUSTED: &str =
        include_str!("../../test_data/http_candles_unadjusted.json");
    const HTTP_CANDLES_NULL: &str = include_str!("../../test_data/http_candles_null.json");
    const HTTP_FUNDINGS: &str = include_str!("../../test_data/http_fundings.json");
    const HTTP_ACCOUNT: &str = include_str!("../../test_data/http_account.json");
    const HTTP_TX: &str = include_str!("../../test_data/http_tx.json");
    const HTTP_SEND_TX_WITH_HEADROOM: &str =
        include_str!("../../test_data/http_send_tx_with_headroom.json");
    const HTTP_SEND_TX_LEGACY: &str = include_str!("../../test_data/http_send_tx_legacy.json");
    const HTTP_SEND_TX_BATCH_WITH_HEADROOM: &str =
        include_str!("../../test_data/http_send_tx_batch_with_headroom.json");
    const HTTP_SEND_TX_BATCH_LEGACY: &str =
        include_str!("../../test_data/http_send_tx_batch_legacy.json");

    #[rstest]
    fn test_binary_option_events_decode_multiple_books_and_recurrence() {
        let page: LighterEvents = serde_json::from_str(include_str!(
            "../../test_data/http_binary_option_events.json"
        ))
        .unwrap();

        let [one_off, recurrent] = page.events.as_slice() else {
            panic!("expected two events");
        };

        let [first, second] = one_off.order_books.as_slice() else {
            panic!("expected two books for the one-off event");
        };

        let [recurring_book] = recurrent.order_books.as_slice() else {
            panic!("expected one book for the recurrent event");
        };

        let encoded = serde_json::to_string(&page).unwrap();
        let round_trip: LighterEvents = serde_json::from_str(&encoded).unwrap();
        assert_eq!(round_trip, page);

        assert_eq!(page.code, 200);
        assert_eq!(page.next_cursor, Some(41));
        assert_eq!(one_off.event_id, 92);
        assert_eq!(one_off.event_kind, LighterEventKind::OneOff);
        assert_eq!(one_off.creator_account_index, 11);
        assert_eq!(one_off.created_at, 1_797_468_323_173);
        assert_eq!(one_off.start_at, 1_797_468_254_121);
        assert_eq!(one_off.end_at, 1_797_503_400_000);
        assert_eq!(
            one_off.metadata,
            serde_json::json!({
                "outcomes": [{"market_id": 4331, "label": "A"}, {"market_id": 4332, "label": "B"}],
                "operator": {"name": "Example"},
                "future": {"unknown": [null, true, 9_007_199_254_740_993_i64]}
            })
        );
        assert_eq!(one_off.recurrence_period_seconds, 0);
        assert_eq!(first.order_book.market_id, 4331);
        assert_eq!(second.order_book.market_id, 4332);
        assert_eq!(first.size_decimals, 3);
        assert_eq!(first.price_decimals, 3);
        let book = &first.order_book;
        assert_eq!(book.market_type, LighterProductType::BinaryOptions);
        assert_eq!(book.supported_size_decimals, 3);
        assert_eq!(book.supported_price_decimals, 3);
        assert_eq!(book.supported_quote_decimals, 6);
        assert_eq!(book.created_at.as_deref(), Some("1797468290104"));
        assert_eq!(book.start_timestamp, Some(1_797_468_254_121));
        assert_eq!(book.end_timestamp, Some(1_797_503_400_000));
        assert_eq!(book.taker_fee, dec!(2.5000));
        assert_eq!(book.maker_fee, dec!(0.0000));
        assert_eq!(book.is_taker_fee_enabled, Some(true));
        assert_eq!(book.is_maker_fee_enabled, Some(false));
        assert_eq!(book.min_base_amount, dec!(0.001));
        assert_eq!(book.min_quote_amount, dec!(1.000000));
        assert_eq!(book.order_quote_limit, dec!(100.000000));
        assert_eq!(book.open_interest_limit, Some(dec!(500.000)));
        assert_eq!(book.operator_account_index, Some(17));
        assert_eq!(book.fee_collector_account_index, Some(23));
        assert_eq!(book.market_deployer.as_deref(), Some("example"));
        assert_eq!(book.status, LighterMarketStatus::Settled);
        assert_eq!(book.is_frozen, Some(true));
        assert_eq!(book.settlement_cap, Some(1000));
        assert_eq!(book.settlement_type, Some(0));
        assert_eq!(book.settlement_price, Some(1000));
        assert_eq!(book.default_price, Some(500));
        assert_eq!(book.outcome, Some(2));
        assert_eq!(
            first.stats,
            LighterBinaryOptionMarketStats {
                symbol: Ustr::from("EXAMPLE-A"),
                market_id: 4331,
                mid_price: Some(dec!(0.345)),
                best_ask_price: Some(dec!(0.349)),
                best_bid_price: Some(dec!(0.341)),
                last_trade_price: dec!(0.351),
                daily_base_token_volume: dec!(19.875),
                daily_quote_token_volume: dec!(10000000000.000002),
                daily_price_low: dec!(0.125),
                daily_price_high: dec!(0.875),
                daily_price_change: dec!(-0.25),
                lifetime_quote_token_volume: dec!(21.625),
                lifetime_base_token_volume: Some(dec!(0)),
                open_interest: dec!(37.250),
                status: LighterMarketStatus::Settled,
                outcome: 2,
            }
        );
        assert_eq!(recurrent.event_id, 13780);
        assert_eq!(recurrent.event_kind, LighterEventKind::Recurrent);
        assert_eq!(recurrent.recurrence_period_seconds, 900);
        assert_eq!(recurrent.start_at, 1_797_489_900_000);
        assert_eq!(recurrent.end_at, 1_797_490_800_000);
        assert_eq!(
            recurrent.lifetime_quote_token_volume,
            dec!(49000000000.000004)
        );
        assert_eq!(recurring_book.order_book.market_id, 17815);
        assert_eq!(
            recurring_book.order_book.start_timestamp,
            Some(1_797_482_700_000)
        );
        assert_eq!(
            recurring_book.stats.lifetime_base_token_volume,
            Some(dec!(568.7))
        );
    }

    #[rstest]
    #[case::missing(false)]
    #[case::null(true)]
    fn test_binary_option_event_allows_no_books(#[case] null: bool) {
        let mut page: serde_json::Value = serde_json::from_str(include_str!(
            "../../test_data/http_binary_option_events.json"
        ))
        .unwrap();
        let event = page["events"][0].as_object_mut().unwrap();
        if null {
            event.insert("order_books".to_string(), serde_json::Value::Null);
        } else {
            event.remove("order_books");
        }

        let decoded: LighterEvents = serde_json::from_value(page).unwrap();

        assert!(decoded.events[0].order_books.is_empty());
        assert_eq!(decoded.events[1].order_books[0].order_book.market_id, 17815);
    }

    #[rstest]
    #[case::active_selected(
        serde_json::json!({"DelayMsOptions": {"normal": 140, "news": 1000}, "ActiveDelay": "news"}),
        Some(1000),
    )]
    #[case::explicit_zero(
        serde_json::json!({"DelayMsOptions": {"fast": 0, "news": 2500}, "ActiveDelay": "fast"}),
        Some(0),
    )]
    #[case::unknown_active_key(
        serde_json::json!({"DelayMsOptions": {"normal": 140}, "ActiveDelay": "missing"}),
        None,
    )]
    #[case::missing_active_delay(
        serde_json::json!({"DelayMsOptions": {"normal": 140}}),
        None,
    )]
    #[case::negative_delay_ignored(
        serde_json::json!({"DelayMsOptions": {"normal": -5}, "ActiveDelay": "normal"}),
        None,
    )]
    #[case::non_integer_delay_ignored(
        serde_json::json!({"DelayMsOptions": {"normal": "140"}, "ActiveDelay": "normal"}),
        None,
    )]
    #[case::absent(serde_json::json!({}), None)]
    fn test_parse_taker_delay_ms(
        #[case] metadata: serde_json::Value,
        #[case] expected: Option<u64>,
    ) {
        assert_eq!(parse_taker_delay_ms(&metadata), expected);
    }

    #[rstest]
    fn test_binary_option_rest_positions_distinguish_missing_empty_and_malformed() {
        let mut account = serde_json::json!({
            "account_index": 7,
            "account_type": 1,
            "status": 0,
            "l1_address": "0x0000000000000000000000000000000000000001"
        });
        let missing: LighterAccountDetail = serde_json::from_value(account.clone()).unwrap();

        account["bo_positions"] = serde_json::json!([]);
        let empty: LighterAccountDetail = serde_json::from_value(account.clone()).unwrap();

        account["bo_positions"] = serde_json::Value::Null;
        let malformed: LighterAccountDetail = serde_json::from_value(account.clone()).unwrap();

        account["bo_positions"] = serde_json::json!([{
            "market_id": 4206,
            "sign": 1,
            "size": "123.4567",
            "entry_quote": "31.278904",
            "avg_entry_price": "0.253"
        }]);
        let populated: LighterAccountDetail = serde_json::from_value(account).unwrap();

        assert_eq!(missing.bo_positions, None);
        assert_eq!(
            empty.bo_positions,
            Some(LighterBinaryOptionPositions::Positions(vec![]))
        );
        assert_eq!(
            malformed.bo_positions,
            Some(LighterBinaryOptionPositions::Malformed(
                serde_json::Value::Null
            ))
        );
        assert_eq!(
            populated.bo_positions,
            Some(LighterBinaryOptionPositions::Positions(vec![
                LighterBinaryOptionPosition {
                    market_id: 4206,
                    sign: 1,
                    size: dec!(123.4567),
                    entry_quote: dec!(31.278904),
                    avg_entry_price: dec!(0.253),
                }
            ]))
        );
    }

    #[rstest]
    fn test_tx_retains_lifecycle_metadata() {
        let tx: LighterTx = serde_json::from_str(HTTP_TX).unwrap();

        assert_eq!(tx.transaction_index, Some(13));
        assert_eq!(
            tx.l1_address.as_deref(),
            Some("0x000000000000000000000000000000000000abcd")
        );
        assert_eq!(tx.expire_at, Some(1_700_000_995_001));
        assert_eq!(tx.block_height, Some(1_500_002));
        assert_eq!(tx.queued_at, Some(1_699_999_990_003));
        assert_eq!(tx.executed_at, Some(1_700_000_000_005));
        assert_eq!(tx.sequence_index, Some(9_007_199_254_740_993));
        assert_eq!(tx.parent_hash.as_deref(), Some(""));
        assert_eq!(tx.transaction_time, Some(1_700_000_000_005_019));
        assert_eq!(tx.committed_at, Some(1_700_000_001_000));
        assert_eq!(tx.verified_at, Some(0));
        assert_eq!(
            serde_json::to_value(tx).unwrap(),
            serde_json::from_str::<serde_json::Value>(HTTP_TX).unwrap()
        );
    }

    #[rstest]
    fn test_tx_ignores_invalid_optional_metadata() {
        let mut value: serde_json::Value = serde_json::from_str(HTTP_TX).unwrap();
        value["transaction_index"] = "13".into();
        value["parent_hash"] = 4.into();
        value["committed_at"] = serde_json::Value::Null;
        value.as_object_mut().unwrap().remove("executed_at");

        let tx: LighterTx = serde_json::from_value(value).unwrap();

        assert_eq!(tx.hash, "abc123");
        assert_eq!(tx.status, LighterTxStatus::Executed);
        assert_eq!(tx.transaction_index, None);
        assert_eq!(tx.parent_hash, None);
        assert_eq!(tx.committed_at, None);
        assert_eq!(tx.executed_at, None);
        assert_eq!(tx.verified_at, Some(0));
    }

    #[rstest]
    fn test_account_response_deserializes_live_shape() {
        let response: LighterAccountsResponse = serde_json::from_str(HTTP_ACCOUNT).unwrap();

        assert_eq!(response.code, 200);
        assert_eq!(response.total, 1);
        assert_eq!(response.accounts.len(), 1);
        let account = &response.accounts[0];
        assert_eq!(account.account_index, 123_456);
        assert_eq!(account.account_type, 0);
        assert_eq!(account.status, 1);
        assert_eq!(
            account.l1_address,
            "0x0000000000000000000000000000000000000000"
        );
    }

    #[rstest]
    fn test_account_response_allows_missing_or_null_accounts() {
        let missing = serde_json::json!({"code": 200, "total": 0});
        let null = serde_json::json!({"code": 200, "total": 0, "accounts": null});

        let missing: LighterAccountsResponse = serde_json::from_value(missing).unwrap();
        let null: LighterAccountsResponse = serde_json::from_value(null).unwrap();

        assert!(missing.accounts.is_empty());
        assert!(null.accounts.is_empty());
    }

    #[rstest]
    fn test_send_tx_batch_response_allows_missing_or_null_tx_hash() {
        let missing = serde_json::json!({
            "code": 200,
            "predicted_execution_time_ms": 1_751_465_475,
        });
        let null = serde_json::json!({
            "code": 200,
            "tx_hash": null,
            "predicted_execution_time_ms": 1_751_465_475,
        });

        let missing: LighterSendTxBatchResponse = serde_json::from_value(missing).unwrap();
        let null: LighterSendTxBatchResponse = serde_json::from_value(null).unwrap();

        assert!(missing.tx_hash.is_empty());
        assert!(null.tx_hash.is_empty());
    }

    #[rstest]
    #[case::with_headroom(HTTP_SEND_TX_WITH_HEADROOM, Some(17))]
    #[case::legacy(HTTP_SEND_TX_LEGACY, None)]
    fn test_send_tx_response_deserializes_optional_remaining_send_tx(
        #[case] fixture: &str,
        #[case] expected: Option<i64>,
    ) {
        let response: LighterSendTxResponse = serde_json::from_str(fixture).unwrap();

        assert_eq!(response.code, 200);
        assert_eq!(response.message, None);
        assert_eq!(response.tx_hash, "0xabc");
        assert_eq!(response.predicted_execution_time_ms, 1_751_465_474);
        assert_eq!(response.volume_quota_remaining, Some(123));
        assert_eq!(response.remaining_send_tx, expected);

        let serialized = serde_json::to_value(&response).unwrap();
        assert_eq!(
            serialized.get("remaining_send_tx").is_some(),
            expected.is_some()
        );

        if let Some(expected) = expected {
            assert_eq!(serialized["remaining_send_tx"], expected);
        }
    }

    #[rstest]
    #[case::with_headroom(HTTP_SEND_TX_BATCH_WITH_HEADROOM, Some(18))]
    #[case::legacy(HTTP_SEND_TX_BATCH_LEGACY, None)]
    fn test_send_tx_batch_response_deserializes_optional_remaining_send_tx(
        #[case] fixture: &str,
        #[case] expected: Option<i64>,
    ) {
        let response: LighterSendTxBatchResponse = serde_json::from_str(fixture).unwrap();

        assert_eq!(response.code, 200);
        assert_eq!(response.message, None);
        assert_eq!(response.tx_hash, vec!["0xabc", "0xdef"]);
        assert_eq!(response.predicted_execution_time_ms, 1_751_465_475);
        assert_eq!(response.volume_quota_remaining, Some(122));
        assert_eq!(response.remaining_send_tx, expected);

        let serialized = serde_json::to_value(&response).unwrap();
        assert_eq!(
            serialized.get("remaining_send_tx").is_some(),
            expected.is_some()
        );

        if let Some(expected) = expected {
            assert_eq!(serialized["remaining_send_tx"], expected);
        }
    }

    #[rstest]
    fn test_market_wire_metadata_is_retained_in_summaries_and_details() {
        let market_fields = serde_json::json!({
            "created_at": "2026-01-02T03:04:05Z",
            "default_price": 37,
            "end_timestamp": 1_800_000_001,
            "fee_collector_account_index": 281_474_976_710_654_i64,
            "is_frozen": true,
            "is_maker_fee_enabled": false,
            "is_taker_fee_enabled": true,
            "market_deployer": "0x000000000000000000000000000000000000abcd",
            "multiplier": "1.0123456789012345678901234567",
            "open_interest": "11.25",
            "open_interest_limit": "72057594037927936.012345678901",
            "open_interest_usd": "12.5317",
            "operator_account_index": 343_597_383_691_i64,
            "outcome": 2,
            "settlement_cap": 100,
            "settlement_price": 62,
            "settlement_type": 1,
            "start_timestamp": 1_799_999_999,
        });
        let mut books: serde_json::Value = serde_json::from_str(HTTP_ORDER_BOOKS).unwrap();
        let mut details: serde_json::Value =
            serde_json::from_str(HTTP_ORDER_BOOK_DETAILS_WIDENED_IDS).unwrap();

        for (name, value) in market_fields.as_object().unwrap() {
            books["order_books"][0][name] = value.clone();
            details["order_book_details"][0][name] = value.clone();
            details["spot_order_book_details"][0][name] = value.clone();
        }

        let perp = &mut details["order_book_details"][0];
        perp["open_interest"] = serde_json::json!(23.125);
        perp["base_interest_rate"] = "0.0001".into();
        perp["funding_clamp_big"] = "0.008".into();
        perp["funding_clamp_small"] = "0.0015".into();
        perp["funding_premium_multiplier"] = 150_u16.into();
        perp["index_price"] = "1301.12345678901234567890123".into();
        perp["mark_price"] = "1302.25".into();
        perp["market_flags"] = 9_007_199_254_740_993_i64.into();

        let books: LighterOrderBooks = serde_json::from_value(books).unwrap();
        let details: LighterOrderBookDetails = serde_json::from_value(details).unwrap();
        let perp = &details.order_book_details[0];
        let spot = &details.spot_order_book_details[0];
        for market in [&books.order_books[0], &perp.order_book, &spot.order_book] {
            assert_eq!(market.created_at.as_deref(), Some("2026-01-02T03:04:05Z"));
            assert_eq!(market.default_price, Some(37));
            assert_eq!(market.end_timestamp, Some(1_800_000_001));
            assert_eq!(
                market.fee_collector_account_index,
                Some(281_474_976_710_654)
            );
            assert_eq!(market.is_frozen, Some(true));
            assert_eq!(market.is_maker_fee_enabled, Some(false));
            assert_eq!(market.is_taker_fee_enabled, Some(true));
            assert_eq!(
                market.market_deployer.as_deref(),
                Some("0x000000000000000000000000000000000000abcd"),
            );
            assert_eq!(
                market.multiplier,
                Some(dec!(1.0123456789012345678901234567))
            );
            assert_eq!(
                market.open_interest_limit,
                Some(dec!(72057594037927936.012345678901))
            );
            assert_eq!(market.open_interest_usd, Some(dec!(12.5317)));
            assert_eq!(market.operator_account_index, Some(343_597_383_691));
            assert_eq!(market.outcome, Some(2));
            assert_eq!(market.settlement_cap, Some(100));
            assert_eq!(market.settlement_price, Some(62));
            assert_eq!(market.settlement_type, Some(1));
            assert_eq!(market.start_timestamp, Some(1_799_999_999));
        }

        assert_eq!(books.order_books[0].open_interest, Some(dec!(11.25)));
        assert_eq!(spot.order_book.open_interest, Some(dec!(11.25)));
        assert_eq!(perp.order_book.open_interest, None);
        assert_eq!(perp.open_interest, dec!(23.125));
        assert_eq!(perp.base_interest_rate, Some(dec!(0.0001)));
        assert_eq!(perp.funding_clamp_big, Some(dec!(0.008)));
        assert_eq!(perp.funding_clamp_small, Some(dec!(0.0015)));
        assert_eq!(perp.funding_premium_multiplier, Some(150));
        assert_eq!(perp.index_price, Some(dec!(1301.12345678901234567890123)));
        assert_eq!(perp.mark_price, Some(dec!(1302.25)));
        assert_eq!(perp.market_flags, Some(9_007_199_254_740_993));

        let mut with_both = perp.clone();
        with_both.order_book.open_interest = Some(dec!(11.25));
        let serialized = serde_json::to_string(&with_both).unwrap();
        assert_eq!(serialized.matches("\"open_interest\":").count(), 1);
        assert_eq!(
            serde_json::from_str::<LighterPerpOrderBookDetail>(&serialized).unwrap(),
            *perp
        );
    }

    #[rstest]
    fn test_candles_retains_unadjusted_prices_at_source_precision() {
        let candles: LighterCandles = serde_json::from_str(HTTP_CANDLES_UNADJUSTED).unwrap();
        let candle = &candles.candles[0];

        assert_eq!(candle.open, dec!(2361.11));
        assert_eq!(
            candle.unadjusted_open,
            Some(dec!(1.0123456789012345678901234567))
        );
        assert_eq!(
            candle.unadjusted_high,
            Some(dec!(2.0123456789012345678901234567))
        );
        assert_eq!(candle.unadjusted_low, Some(Decimal::ZERO));
        assert_eq!(
            candle.unadjusted_close,
            Some(dec!(1.5123456789012345678901234567))
        );
        let serialized = serde_json::to_value(candle).unwrap();
        assert_eq!(serialized["O"], "1.0123456789012345678901234567");
        assert_eq!(serialized["H"], "2.0123456789012345678901234567");
        assert_eq!(serialized["L"], "0");
        assert_eq!(serialized["C"], "1.5123456789012345678901234567");
    }

    #[rstest]
    fn test_order_book_details_deserializes_live_shape() {
        let details: LighterOrderBookDetails =
            serde_json::from_str(HTTP_ORDER_BOOK_DETAILS).unwrap();

        assert_eq!(details.code, 200);
        assert_eq!(details.order_book_details.len(), 1);
        assert_eq!(
            details.order_book_details[0].order_book.market_type,
            LighterProductType::Perp,
        );
        assert_eq!(details.order_book_details[0].price_decimals, 2);
        assert_eq!(
            details.order_book_details[0].last_trade_price,
            Decimal::new(236_131, 2),
        );
        assert_eq!(
            details.order_book_details[0].daily_base_token_volume,
            Decimal::new(1_953_991_521, 4),
        );
        assert_eq!(
            details.order_book_details[0]
                .market_config
                .market_margin_mode,
            LighterPositionMarginMode::Cross,
        );
        assert!(details.spot_order_book_details.is_empty());
    }

    #[rstest]
    fn test_order_book_details_deserializes_widened_market_ids() {
        let details: LighterOrderBookDetails =
            serde_json::from_str(HTTP_ORDER_BOOK_DETAILS_WIDENED_IDS).unwrap();

        assert_eq!(details.code, 200);
        assert_eq!(details.order_book_details.len(), 2);
        assert_eq!(details.spot_order_book_details.len(), 2);

        let perp_ids: Vec<i64> = details
            .order_book_details
            .iter()
            .map(|d| d.order_book.market_id)
            .collect();
        assert_eq!(perp_ids, vec![4095, 40_000]);
        assert!(
            details
                .order_book_details
                .iter()
                .all(|d| d.order_book.market_type == LighterProductType::Perp)
        );

        let spot_ids: Vec<i64> = details
            .spot_order_book_details
            .iter()
            .map(|d| d.order_book.market_id)
            .collect();
        assert_eq!(spot_ids, vec![4098, 50_000]);
        assert!(
            details
                .spot_order_book_details
                .iter()
                .all(|d| d.order_book.market_type == LighterProductType::Spot)
        );
    }

    #[rstest]
    fn test_recent_trades_allow_omitted_fee_fields() {
        let trades: LighterTrades = serde_json::from_str(HTTP_RECENT_TRADES).unwrap();

        assert_eq!(trades.trades.len(), 1);
        assert_eq!(
            trades.trades[0].trade_id_str.as_deref(),
            Some("19211490282")
        );
        assert_eq!(trades.trades[0].taker_fee, None);
        assert_eq!(trades.trades[0].maker_fee, Some(28));
    }

    #[rstest]
    #[case(None, None)]
    #[case(Some(31), Some(72))]
    fn test_trade_preserves_order_versions(#[case] ask: Option<u64>, #[case] bid: Option<u64>) {
        let mut wire: serde_json::Value = serde_json::from_str(HTTP_RECENT_TRADES).unwrap();
        if let (Some(ask), Some(bid)) = (ask, bid) {
            wire["trades"][0]["ask_order_version"] = serde_json::json!(ask);
            wire["trades"][0]["bid_order_version"] = serde_json::json!(bid);
        }

        let trades: LighterTrades = serde_json::from_value(wire.clone()).unwrap();

        assert_eq!(trades.trades[0].ask_order_version, ask);
        assert_eq!(trades.trades[0].bid_order_version, bid);
        let encoded = serde_json::to_value(&trades.trades[0]).unwrap();

        for key in ["ask_order_version", "bid_order_version"] {
            assert_eq!(encoded.get(key), wire["trades"][0].get(key));
        }
    }

    #[rstest]
    fn test_recent_trades_deserializes_null_trades_as_empty() {
        let trades: LighterTrades = serde_json::from_str(HTTP_RECENT_TRADES_NULL).unwrap();

        assert_eq!(trades.code, 200);
        assert!(trades.trades.is_empty());
    }

    #[rstest]
    fn test_recent_trades_deserializes_missing_trades_as_empty() {
        let trades: LighterTrades = serde_json::from_str(HTTP_RECENT_TRADES_MISSING).unwrap();

        assert_eq!(trades.code, 200);
        assert!(trades.trades.is_empty());
    }

    #[rstest]
    fn test_candles_deserializes_live_shape_with_omitted_raw_fields() {
        let candles: LighterCandles = serde_json::from_str(HTTP_CANDLES).unwrap();

        assert_eq!(candles.code, 200);
        assert_eq!(candles.resolution, LighterCandleResolution::OneMinute);
        assert_eq!(candles.candles.len(), 2);
        assert_eq!(candles.candles[0].timestamp, 1_700_000_000_000);
        assert_eq!(candles.candles[0].open, Decimal::new(236_111, 2));
        assert_eq!(candles.candles[0].high, Decimal::new(236_222, 2));
        assert_eq!(candles.candles[0].low, Decimal::new(236_000, 2));
        assert_eq!(candles.candles[0].close, Decimal::new(236_131, 2));
        assert_eq!(candles.candles[0].volume_base, Decimal::new(12_345, 4));
        assert_eq!(candles.candles[0].last_trade_id, 19_211_490_282);
        assert_eq!(candles.candles[0].unadjusted_open, None);
        assert_eq!(candles.candles[0].unadjusted_high, None);
        assert_eq!(candles.candles[0].unadjusted_low, None);
        assert_eq!(candles.candles[0].unadjusted_close, None);
    }

    #[rstest]
    fn test_candles_deserializes_null_candles_as_empty() {
        let candles: LighterCandles = serde_json::from_str(HTTP_CANDLES_NULL).unwrap();

        assert_eq!(candles.code, 200);
        assert_eq!(candles.resolution, LighterCandleResolution::OneMinute);
        assert!(candles.candles.is_empty());
    }

    #[rstest]
    #[case("o")]
    #[case("h")]
    #[case("l")]
    #[case("c")]
    fn test_candle_missing_or_null_ohlc_deserializes_as_zero(#[case] field: &str) {
        let base = serde_json::json!({
            "t": 1_700_000_000_000_i64,
            "o": "1",
            "h": "1",
            "l": "1",
            "c": "1",
            "v": "1",
            "V": "1",
            "i": 1,
        });
        let mut missing = base.clone();
        missing.as_object_mut().unwrap().remove(field);
        let mut null = base;
        null[field] = serde_json::Value::Null;

        let missing: LighterCandle = serde_json::from_value(missing).unwrap();
        let null: LighterCandle = serde_json::from_value(null).unwrap();

        let value_for = |candle: &LighterCandle| match field {
            "o" => candle.open,
            "h" => candle.high,
            "l" => candle.low,
            "c" => candle.close,
            _ => unreachable!(),
        };

        assert_eq!(value_for(&missing), Decimal::ZERO);
        assert_eq!(value_for(&null), Decimal::ZERO);
    }

    #[rstest]
    fn test_fundings_deserializes_live_shape() {
        let fundings: LighterFundings = serde_json::from_str(HTTP_FUNDINGS).unwrap();

        assert_eq!(fundings.code, 200);
        assert_eq!(fundings.resolution, LighterFundingResolution::OneHour);
        assert_eq!(fundings.fundings.len(), 2);
        assert_eq!(fundings.fundings[0].timestamp, 1_778_702_400);
        assert_eq!(fundings.fundings[0].rate, Decimal::new(12, 4));
        assert_eq!(
            fundings.fundings[0].direction,
            LighterFundingDirection::Long
        );
        assert_eq!(
            fundings.fundings[1].direction,
            LighterFundingDirection::Short
        );
    }

    #[rstest]
    fn test_order_books_deserializes_live_shape() {
        let order_books: LighterOrderBooks = serde_json::from_str(HTTP_ORDER_BOOKS).unwrap();

        assert_eq!(order_books.code, 200);
        assert_eq!(order_books.order_books.len(), 1);
        assert_eq!(order_books.order_books[0].symbol, Ustr::from("ETH"));
        assert_eq!(
            order_books.order_books[0].market_type,
            LighterProductType::Perp
        );
        assert_eq!(
            order_books.order_books[0].status,
            LighterMarketStatus::Active
        );
        assert_eq!(order_books.order_books[0].supported_price_decimals, 2);
    }

    #[rstest]
    fn test_order_books_deserializes_widened_market_ids() {
        let order_books: LighterOrderBooks =
            serde_json::from_str(HTTP_ORDER_BOOKS_WIDENED_IDS).unwrap();

        assert_eq!(order_books.code, 200);
        assert_eq!(order_books.order_books.len(), 2);
        assert_eq!(order_books.order_books[0].market_id, 4095);
        assert_eq!(
            order_books.order_books[0].market_type,
            LighterProductType::Perp
        );
        assert_eq!(order_books.order_books[1].market_id, 50_000);
        assert_eq!(
            order_books.order_books[1].market_type,
            LighterProductType::Spot
        );
    }

    #[rstest]
    fn test_order_book_orders_deserializes_live_shape() {
        let book: LighterOrderBookOrders = serde_json::from_str(HTTP_ORDER_BOOK_ORDERS).unwrap();

        assert_eq!(book.total_asks, 1);
        assert_eq!(book.asks[0].order_id, "281476929689581");
        assert_eq!(book.asks[0].price, Decimal::from_str("2361.32").unwrap());
        assert_eq!(book.total_bids, 1);
        assert_eq!(
            book.bids[0].remaining_base_amount,
            Decimal::from_str("3.4125").unwrap(),
        );
    }

    #[rstest]
    fn test_order_book_depth_deserializes_live_shape() {
        let depth: LighterOrderBookDepth = serde_json::from_str(HTTP_ORDER_BOOK_DEPTH).unwrap();

        assert_eq!(depth.code, 200);
        assert_eq!(depth.asks[0].price, Decimal::from_str("2352.74").unwrap());
        assert_eq!(depth.bids[0].size, Decimal::from_str("0.2125").unwrap());
        assert_eq!(depth.offset, 1_558_300);
        assert_eq!(depth.nonce, 9_182_390_020);
    }

    #[rstest]
    fn test_order_book_depth_deserializes_null_sides_as_empty() {
        let depth: LighterOrderBookDepth =
            serde_json::from_str(HTTP_ORDER_BOOK_DEPTH_NULL).unwrap();

        assert_eq!(depth.code, 200);
        assert!(depth.asks.is_empty());
        assert!(depth.bids.is_empty());
        assert_eq!(depth.offset, 1);
        assert_eq!(depth.nonce, 0);
    }

    #[rstest]
    fn test_orders_deserializes_live_shape() {
        let orders: LighterOrders = serde_json::from_str(HTTP_ORDERS).unwrap();

        assert_eq!(orders.next_cursor.as_deref(), Some("cursor-1"));
        assert_eq!(orders.orders.len(), 1);
        assert_eq!(orders.orders[0].order_type, LighterOrderKind::Limit);
        assert_eq!(
            orders.orders[0].time_in_force,
            LighterOrderTimeInForce::GoodTillTime,
        );
        assert_eq!(orders.orders[0].status, LighterOrderStatus::Open);
        assert_eq!(orders.orders[0].trigger_status, LighterTriggerStatus::Na);
        assert_eq!(orders.orders[0].side, Some(LighterOrderSide::Sell));
        assert!(orders.orders[0].is_ask);
    }

    #[rstest]
    #[case(None)]
    #[case(Some(173))]
    fn test_order_preserves_order_version(#[case] version: Option<u64>) {
        let mut wire: serde_json::Value = serde_json::from_str(HTTP_ORDERS).unwrap();
        if let Some(version) = version {
            wire["orders"][0]["order_version"] = serde_json::json!(version);
        }

        let orders: LighterOrders = serde_json::from_value(wire.clone()).unwrap();

        assert_eq!(orders.orders[0].order_version, version);
        assert_eq!(
            serde_json::to_value(&orders.orders[0])
                .unwrap()
                .get("order_version"),
            wire["orders"][0].get("order_version"),
        );
    }

    #[rstest]
    fn test_orders_allows_empty_side_with_is_ask() {
        let mut value: serde_json::Value = serde_json::from_str(HTTP_ORDERS).unwrap();
        value["orders"][0]["side"] = serde_json::Value::String(String::new());

        let orders: LighterOrders = serde_json::from_value(value).unwrap();

        assert_eq!(orders.orders[0].side, None);
        assert!(orders.orders[0].is_ask);
    }

    #[rstest]
    #[case::funding_true_rfq_false(Some(true), false)]
    #[case::funding_false_rfq_true(Some(false), true)]
    #[case::funding_absent_rfq_true(None, true)]
    #[case::funding_absent_rfq_false(None, false)]
    fn test_market_config_optional_funding_flag(
        #[case] funding_fee_discounts_enabled: Option<bool>,
        #[case] rfq_enabled: bool,
    ) {
        let mut payload: serde_json::Value = serde_json::from_str(HTTP_ORDER_BOOK_DETAILS).unwrap();
        let config = &mut payload["order_book_details"][0]["market_config"];
        config["rfq_enabled"] = serde_json::json!(rfq_enabled);

        match funding_fee_discounts_enabled {
            Some(enabled) => config["funding_fee_discounts_enabled"] = serde_json::json!(enabled),
            None => {
                config
                    .as_object_mut()
                    .unwrap()
                    .remove("funding_fee_discounts_enabled");
            }
        }

        let expected = LighterMarketConfig {
            market_margin_mode: LighterPositionMarginMode::Cross,
            insurance_fund_account_index: 281_474_976_710_655,
            liquidation_mode: 0,
            force_reduce_only: false,
            trading_hours: String::new(),
            funding_fee_discounts_enabled,
            hidden: false,
            rfq_enabled,
        };

        let config: LighterMarketConfig =
            serde_json::from_value(payload["order_book_details"][0]["market_config"].clone())
                .unwrap();
        let details: LighterOrderBookDetails = serde_json::from_value(payload).unwrap();

        assert_eq!(config, expected);
        assert_eq!(details.order_book_details.len(), 1);
        assert_eq!(details.order_book_details[0].market_config, expected);
        assert_eq!(
            serde_json::to_value(&expected)
                .unwrap()
                .get("funding_fee_discounts_enabled"),
            funding_fee_discounts_enabled
                .map(|enabled| serde_json::json!(enabled))
                .as_ref(),
        );
    }

    #[rstest]
    fn test_market_config_requires_rfq_enabled() {
        let mut payload: serde_json::Value = serde_json::from_str(HTTP_ORDER_BOOK_DETAILS).unwrap();
        payload["order_book_details"][0]["market_config"]
            .as_object_mut()
            .unwrap()
            .remove("rfq_enabled");

        let err = serde_json::from_value::<LighterOrderBookDetails>(payload).unwrap_err();

        assert!(err.to_string().contains("missing field `rfq_enabled`"));
    }

    #[rstest]
    #[case::binary_options(
        "binary_options",
        "waiting-for-settlement",
        LighterProductType::BinaryOptions,
        LighterMarketStatus::WaitingForSettlement
    )]
    #[case::in_settlement(
        "binary_options",
        "in-settlement",
        LighterProductType::BinaryOptions,
        LighterMarketStatus::InSettlement
    )]
    #[case::settled(
        "binary_options",
        "settled",
        LighterProductType::BinaryOptions,
        LighterMarketStatus::Settled
    )]
    #[case::unfamiliar(
        "future_kind",
        "future-status",
        LighterProductType::Other,
        LighterMarketStatus::Unknown
    )]
    fn test_order_books_keeps_siblings_of_other_market_classifications(
        #[case] market_type: &str,
        #[case] status: &str,
        #[case] expected_market_type: LighterProductType,
        #[case] expected_status: LighterMarketStatus,
    ) {
        let mut payload: serde_json::Value = serde_json::from_str(HTTP_ORDER_BOOKS).unwrap();
        let mut unfamiliar = payload["order_books"][0].clone();
        unfamiliar["symbol"] = serde_json::json!("BTC-UPDOWN");
        unfamiliar["market_id"] = serde_json::json!(7001);
        unfamiliar["market_type"] = serde_json::json!(market_type);
        unfamiliar["status"] = serde_json::json!(status);
        payload["order_books"]
            .as_array_mut()
            .unwrap()
            .insert(0, unfamiliar);
        let healthy: LighterOrderBooks = serde_json::from_str(HTTP_ORDER_BOOKS).unwrap();

        let order_books: LighterOrderBooks = serde_json::from_value(payload).unwrap();

        assert_eq!(order_books.order_books.len(), 2);
        assert_eq!(order_books.order_books[0].symbol, Ustr::from("BTC-UPDOWN"));
        assert_eq!(order_books.order_books[0].market_id, 7001);
        assert_eq!(order_books.order_books[0].market_type, expected_market_type);
        assert_eq!(order_books.order_books[0].status, expected_status);
        assert_eq!(order_books.order_books[1], healthy.order_books[0]);
    }

    #[rstest]
    fn test_orders_keeps_siblings_of_unfamiliar_classifications() {
        let mut payload: serde_json::Value = serde_json::from_str(HTTP_ORDERS).unwrap();
        let mut unfamiliar = payload["orders"][0].clone();
        unfamiliar["order_id"] = serde_json::json!("900");
        unfamiliar["order_index"] = serde_json::json!(900);
        unfamiliar["type"] = serde_json::json!("future-type");
        unfamiliar["time_in_force"] = serde_json::json!("future-tif");
        unfamiliar["status"] = serde_json::json!("future-status");
        unfamiliar["trigger_status"] = serde_json::json!("future-trigger");
        payload["orders"]
            .as_array_mut()
            .unwrap()
            .insert(0, unfamiliar);
        let healthy: LighterOrders = serde_json::from_str(HTTP_ORDERS).unwrap();

        let orders: LighterOrders = serde_json::from_value(payload).unwrap();

        assert_eq!(orders.orders.len(), 2);
        assert_eq!(orders.orders[0].order_id, "900");
        assert_eq!(orders.orders[0].order_type, LighterOrderKind::Other);
        assert_eq!(
            orders.orders[0].time_in_force,
            LighterOrderTimeInForce::Unknown
        );
        assert_eq!(orders.orders[0].status, LighterOrderStatus::Unknown);
        assert_eq!(
            orders.orders[0].trigger_status,
            LighterTriggerStatus::Unknown
        );
        assert_eq!(
            orders.orders[0].filled_base_amount,
            healthy.orders[0].filled_base_amount
        );
        assert_eq!(orders.orders[1], healthy.orders[0]);
    }

    #[rstest]
    fn test_trades_keeps_fill_data_of_unfamiliar_trade_type() {
        let mut payload: serde_json::Value = serde_json::from_str(HTTP_RECENT_TRADES).unwrap();
        let mut unfamiliar = payload["trades"][0].clone();
        unfamiliar["trade_id"] = serde_json::json!(900);
        unfamiliar["trade_id_str"] = serde_json::json!("900");
        unfamiliar["type"] = serde_json::json!("future-trade");
        payload["trades"]
            .as_array_mut()
            .unwrap()
            .insert(0, unfamiliar);
        let healthy: LighterTrades = serde_json::from_str(HTTP_RECENT_TRADES).unwrap();
        let mut expected = healthy.trades[0].clone();
        expected.trade_id = 900;
        expected.trade_id_str = Some("900".to_string());
        expected.trade_type = LighterTradeType::Other;

        let trades: LighterTrades = serde_json::from_value(payload).unwrap();

        assert_eq!(trades.trades.len(), 2);
        assert_eq!(trades.trades[0], expected);
        assert_eq!(trades.trades[1], healthy.trades[0]);
    }
}
