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

//! Deribit HTTP API models and types.
//!
//! Types with decimal fields borrow their JSON tokens, so they deserialize only from borrowed input
//! such as `serde_json::from_str` or `serde_json::from_slice`.

use ahash::AHashMap;
use nautilus_core::serialization::{
    decimal, deserialize_decimal_token_borrowed, deserialize_optional_decimal_token_borrowed,
};
use rust_decimal::Decimal;
use serde::{Deserialize, Deserializer, Serialize, de::DeserializeOwned};
use serde_json::value::RawValue;
use ustr::Ustr;

use crate::common::serialization::{
    deserialize_decimal_token_or_zero_borrowed, deserialize_decimal_token_pairs_borrowed,
    deserialize_decimal_token_vec_borrowed,
};
pub use crate::common::{
    enums::{DeribitCurrency, DeribitOptionType, DeribitProductType},
    models::DeribitTradeLeg,
    rpc::{DeribitJsonRpcError, DeribitJsonRpcRequest, DeribitJsonRpcResponse},
};

/// JSON-RPC 2.0 response payload (either success or error).
#[derive(Debug, Serialize, Deserialize)]
#[serde(untagged)]
pub enum DeribitResponsePayload<T> {
    /// Successful response with result data
    Success { result: T },
    /// Error response with error details
    Error { error: DeribitJsonRpcError },
}

/// Deribit instrument definition.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DeribitInstrument {
    /// The underlying currency being traded
    pub base_currency: Ustr,
    /// Block trade commission for instrument
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub block_trade_commission: Option<Decimal>,
    /// Minimum amount for block trading
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub block_trade_min_trade_amount: Option<Decimal>,
    /// Specifies minimal price change for block trading
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub block_trade_tick_size: Option<Decimal>,
    /// Contract size for instrument
    #[serde(deserialize_with = "deserialize_decimal_token_or_zero_borrowed")]
    pub contract_size: Decimal,
    /// Counter currency for the instrument
    pub counter_currency: Option<Ustr>,
    /// The time when the instrument was first created (milliseconds since UNIX epoch)
    pub creation_timestamp: i64,
    /// The time when the instrument will expire (milliseconds since UNIX epoch)
    pub expiration_timestamp: Option<i64>,
    /// Future type (deprecated, use `instrument_type` instead)
    pub future_type: Option<String>,
    /// Instrument ID
    pub instrument_id: i64,
    /// Unique instrument identifier (e.g., "BTC-PERPETUAL")
    pub instrument_name: Ustr,
    /// Type of the instrument: "linear" or "reversed"
    pub instrument_type: Option<String>,
    /// Indicates if the instrument can currently be traded
    pub is_active: bool,
    /// Product type: `"future"`, `"option"`, `"spot"`, `"future_combo"`, `"option_combo"`
    pub kind: DeribitProductType,
    /// Maker commission for instrument
    #[serde(deserialize_with = "deserialize_decimal_token_or_zero_borrowed")]
    pub maker_commission: Decimal,
    /// Maximal leverage for instrument (only for futures)
    pub max_leverage: Option<i64>,
    /// Maximal liquidation trade commission for instrument (only for futures)
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub max_liquidation_commission: Option<Decimal>,
    /// Minimum amount for trading
    #[serde(deserialize_with = "deserialize_decimal_token_or_zero_borrowed")]
    pub min_trade_amount: Decimal,
    /// The option type (only for options)
    pub option_type: Option<DeribitOptionType>,
    /// Name of price index that is used for this instrument
    pub price_index: Option<String>,
    /// The currency in which the instrument prices are quoted
    pub quote_currency: Ustr,
    /// Settlement currency for the instrument (not present for spot)
    pub settlement_currency: Option<Ustr>,
    /// The settlement period (not present for spot)
    pub settlement_period: Option<String>,
    /// The strike value (only for options)
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub strike: Option<Decimal>,
    /// Taker commission for instrument
    #[serde(deserialize_with = "deserialize_decimal_token_or_zero_borrowed")]
    pub taker_commission: Decimal,
    /// Specifies minimal price change and number of decimal places for instrument prices
    #[serde(deserialize_with = "deserialize_decimal_token_or_zero_borrowed")]
    pub tick_size: Decimal,
    /// Tick size steps for different price ranges
    pub tick_size_steps: Option<Vec<DeribitTickSizeStep>>,
    /// Presence identifies spot instruments routed to Coinbase Exchange.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_cbe_routed: Option<bool>,
    /// Alias for the Coinbase Exchange routing flag.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_csr: Option<bool>,
}

#[derive(Debug, Deserialize)]
pub(super) struct DeribitDeliveryInstrument {
    pub instrument_name: Ustr,
    pub kind: DeribitProductType,
    pub base_currency: Ustr,
    pub settlement_currency: Option<Ustr>,
    pub expiration_timestamp: Option<i64>,
    pub state: Option<String>,
    pub option_type: Option<DeribitOptionType>,
    pub instrument_type: Option<String>,
    pub price_index: Option<String>,
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub strike: Option<Decimal>,
}

#[derive(Debug, Deserialize)]
pub(super) struct DeribitDeliveryPrices {
    pub data: Vec<DeribitDeliveryPrice>,
}

#[derive(Debug, Deserialize)]
pub(super) struct DeribitDeliveryPrice {
    pub date: String,
    #[serde(deserialize_with = "deserialize_decimal_token_borrowed")]
    pub delivery_price: Decimal,
}

#[derive(Debug, Deserialize)]
pub(super) struct DeribitTransactionLog {
    pub logs: Vec<DeribitTransaction>,
    pub continuation: Option<u64>,
}

#[derive(Debug, Deserialize)]
pub(super) struct DeribitTransaction {
    pub timestamp: u64,
    pub instrument_name: Option<Ustr>,
    #[serde(rename = "type")]
    pub kind: String,
    pub side: Option<String>,
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub amount: Option<Decimal>,
}

/// Tick size step definition for price-dependent tick sizes.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DeribitTickSizeStep {
    /// The price from which the increased tick size applies
    #[serde(deserialize_with = "deserialize_decimal_token_or_zero_borrowed")]
    pub above_price: Decimal,
    /// Tick size to be used above the price
    #[serde(deserialize_with = "deserialize_decimal_token_or_zero_borrowed")]
    pub tick_size: Decimal,
}

/// Deribit combo definition from `public/get_combos`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DeribitCombo {
    /// Unique combo identifier, matching the combo instrument name.
    pub id: Ustr,
    /// Combo state, e.g. `active`.
    pub state: String,
    /// Combo leg makeup.
    pub legs: Vec<DeribitComboLeg>,
    /// Combo creation timestamp in milliseconds since UNIX epoch.
    pub creation_timestamp: i64,
    /// Numeric Deribit instrument ID.
    pub instrument_id: i64,
    /// State timestamp in milliseconds since UNIX epoch.
    pub state_timestamp: i64,
}

/// A single leg entry of a Deribit combo definition.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DeribitComboLeg {
    /// Signed leg amount. Positive is long, negative is short.
    #[serde(deserialize_with = "deserialize_decimal_token_or_zero_borrowed")]
    pub amount: Decimal,
    /// Leg instrument name.
    pub instrument_name: Ustr,
}

/// Wrapper for the account summaries response.
///
/// The API returns an object with a `summaries` field containing the array of account summaries,
/// plus account-level metadata.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DeribitAccountSummariesResponse {
    /// Array of per-currency account summaries
    pub summaries: Vec<DeribitAccountSummary>,
    /// Account ID
    #[serde(default)]
    pub id: Option<i64>,
    /// Account email
    #[serde(default)]
    pub email: Option<String>,
    /// System name
    #[serde(default)]
    pub system_name: Option<String>,
    /// Account username
    #[serde(default)]
    pub username: Option<String>,
    /// Account type (e.g., "main", "subaccount")
    #[serde(rename = "type", default)]
    pub account_type: Option<String>,
    /// Account creation timestamp (milliseconds since UNIX epoch)
    #[serde(default)]
    pub creation_timestamp: Option<i64>,
    /// Referrer ID (affiliation program)
    #[serde(default)]
    pub referrer_id: Option<String>,
    /// Whether login is enabled for this account
    #[serde(default)]
    pub login_enabled: Option<bool>,
    /// Whether security keys are enabled
    #[serde(default)]
    pub security_keys_enabled: Option<bool>,
    /// Whether MMP (Market Maker Protection) is enabled
    #[serde(default)]
    pub mmp_enabled: Option<bool>,
    /// Whether inter-user transfers are enabled
    #[serde(default)]
    pub interuser_transfers_enabled: Option<bool>,
    /// Self-trading reject mode
    #[serde(default)]
    pub self_trading_reject_mode: Option<String>,
    /// Whether self-trading is extended to subaccounts
    #[serde(default)]
    pub self_trading_extended_to_subaccounts: Option<bool>,
    /// Block RFQ self match prevention
    #[serde(default)]
    pub block_rfq_self_match_prevention: Option<bool>,
}

/// Account summary for a single currency.
///
/// Contains balance, equity, margin information, and profit/loss data.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DeribitAccountSummary {
    /// Currency code (e.g., "BTC", "ETH")
    pub currency: Ustr,
    /// Account equity (balance + unrealized PnL)
    #[serde(deserialize_with = "deserialize_decimal_token_or_zero_borrowed")]
    pub equity: Decimal,
    /// Account balance
    #[serde(deserialize_with = "deserialize_decimal_token_or_zero_borrowed")]
    pub balance: Decimal,
    /// Available funds for trading
    #[serde(deserialize_with = "deserialize_decimal_token_or_zero_borrowed")]
    pub available_funds: Decimal,
    /// Margin balance (for derivatives)
    #[serde(deserialize_with = "deserialize_decimal_token_or_zero_borrowed")]
    pub margin_balance: Decimal,
    /// Initial margin (required for current positions)
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub initial_margin: Option<Decimal>,
    /// Maintenance margin
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub maintenance_margin: Option<Decimal>,
    /// Total profit/loss
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub total_pl: Option<Decimal>,
    /// Session unrealized profit/loss
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub session_upl: Option<Decimal>,
    /// Session realized profit/loss
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub session_rpl: Option<Decimal>,
    /// Portfolio margining enabled
    #[serde(default)]
    pub portfolio_margining_enabled: Option<bool>,
    /// Margin model (e.g., `"segregated_sm"`, `"cross_sm"`, `"cross_pm"`)
    #[serde(default)]
    pub margin_model: Option<String>,
    /// Whether cross-collateral is enabled for this currency
    #[serde(default)]
    pub cross_collateral_enabled: Option<bool>,
    /// Available withdrawal funds (per-currency withdrawable amount)
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub available_withdrawal_funds: Option<Decimal>,
}

/// Extended account summary with additional account details.
///
/// Returned by `private/get_account_summary` with `extended=true`.
/// Contains all fields from [`DeribitAccountSummary`] plus account metadata,
/// position Greeks, detailed margins, and fee structures.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DeribitAccountSummaryExtended {
    /// Currency code (e.g., "BTC", "ETH")
    pub currency: Ustr,
    /// Account equity (balance + unrealized PnL)
    #[serde(deserialize_with = "deserialize_decimal_token_or_zero_borrowed")]
    pub equity: Decimal,
    /// Account balance
    #[serde(deserialize_with = "deserialize_decimal_token_or_zero_borrowed")]
    pub balance: Decimal,
    /// Available funds for trading
    #[serde(deserialize_with = "deserialize_decimal_token_or_zero_borrowed")]
    pub available_funds: Decimal,
    /// Margin balance (for derivatives)
    #[serde(deserialize_with = "deserialize_decimal_token_or_zero_borrowed")]
    pub margin_balance: Decimal,
    /// Initial margin (required for current positions)
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub initial_margin: Option<Decimal>,
    /// Maintenance margin
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub maintenance_margin: Option<Decimal>,
    /// Total profit/loss
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub total_pl: Option<Decimal>,
    /// Session unrealized profit/loss
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub session_upl: Option<Decimal>,
    /// Session realized profit/loss
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub session_rpl: Option<Decimal>,
    /// Portfolio margining enabled
    #[serde(default)]
    pub portfolio_margining_enabled: Option<bool>,
    // Extended fields below
    /// Account ID
    #[serde(default)]
    pub id: Option<i64>,
    /// Account email
    #[serde(default)]
    pub email: Option<String>,
    /// Account username
    #[serde(default)]
    pub username: Option<String>,
    /// System name
    #[serde(default)]
    pub system_name: Option<String>,
    /// Account type (e.g., "main", "subaccount")
    #[serde(rename = "type", default)]
    pub account_type: Option<String>,
    /// Futures session unrealized P&L
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub futures_session_upl: Option<Decimal>,
    /// Futures session realized P&L
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub futures_session_rpl: Option<Decimal>,
    /// Options session unrealized P&L
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub options_session_upl: Option<Decimal>,
    /// Options session realized P&L
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub options_session_rpl: Option<Decimal>,
    /// Futures profit/loss
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub futures_pl: Option<Decimal>,
    /// Options profit/loss
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub options_pl: Option<Decimal>,
    /// Options delta
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub options_delta: Option<Decimal>,
    /// Options gamma
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub options_gamma: Option<Decimal>,
    /// Options vega
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub options_vega: Option<Decimal>,
    /// Options theta
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub options_theta: Option<Decimal>,
    /// Options value
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub options_value: Option<Decimal>,
    /// Total delta across all positions
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub delta_total: Option<Decimal>,
    /// Projected delta total
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub projected_delta_total: Option<Decimal>,
    /// Projected initial margin
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub projected_initial_margin: Option<Decimal>,
    /// Projected maintenance margin
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub projected_maintenance_margin: Option<Decimal>,
    /// Estimated liquidation ratio
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub estimated_liquidation_ratio: Option<Decimal>,
    /// Available withdrawal funds
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub available_withdrawal_funds: Option<Decimal>,
    /// Spot reserve
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub spot_reserve: Option<Decimal>,
    /// Fee balance
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub fee_balance: Option<Decimal>,
    /// Margin model (e.g., `"segregated_sm"`, `"cross_pm"`)
    #[serde(default)]
    pub margin_model: Option<String>,
    /// Cross collateral enabled
    #[serde(default)]
    pub cross_collateral_enabled: Option<bool>,
    /// Account creation timestamp (milliseconds since UNIX epoch)
    #[serde(default)]
    pub creation_timestamp: Option<i64>,
    /// Whether login is enabled for this account
    #[serde(default)]
    pub login_enabled: Option<bool>,
    /// Whether security keys are enabled
    #[serde(default)]
    pub security_keys_enabled: Option<bool>,
    /// Whether MMP (Market Maker Protection) is enabled
    #[serde(default)]
    pub mmp_enabled: Option<bool>,
    /// Whether inter-user transfers are enabled
    #[serde(default)]
    pub interuser_transfers_enabled: Option<bool>,
    /// Self-trading reject mode
    #[serde(default)]
    pub self_trading_reject_mode: Option<String>,
    /// Whether self-trading is extended to subaccounts
    #[serde(default)]
    pub self_trading_extended_to_subaccounts: Option<bool>,
    /// Referrer ID (affiliation program)
    #[serde(default)]
    pub referrer_id: Option<String>,
    /// Block RFQ self match prevention
    #[serde(default)]
    pub block_rfq_self_match_prevention: Option<bool>,
}

/// Deribit public trade data from the market data API.
///
/// Represents a single trade returned by `/public/get_last_trades_by_instrument_and_time`
/// and other trade-related endpoints.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DeribitPublicTrade {
    /// Trade amount. For perpetual and inverse futures the amount is in USD units.
    /// For options and linear futures it is the underlying base currency coin.
    #[serde(deserialize_with = "deserialize_decimal_token_or_zero_borrowed")]
    pub amount: Decimal,
    /// Trade size in contract units (optional, may be absent in historical trades).
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub contracts: Option<Decimal>,
    /// Direction of the trade: "buy" or "sell"
    pub direction: String,
    /// Index Price at the moment of trade (can be empty for some trade types).
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub index_price: Option<Decimal>,
    /// Unique instrument identifier.
    pub instrument_name: String,
    /// Option implied volatility for the price (Option only).
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub iv: Option<Decimal>,
    /// Optional field (only for trades caused by liquidation).
    #[serde(default)]
    pub liquidation: Option<String>,
    /// Mark Price at the moment of trade (can be empty for some trade types).
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub mark_price: Option<Decimal>,
    /// Price in base currency.
    #[serde(deserialize_with = "deserialize_decimal_token_or_zero_borrowed")]
    pub price: Decimal,
    /// Direction of the "tick" (0 = Plus Tick, 1 = Zero-Plus Tick, 2 = Minus Tick, 3 = Zero-Minus Tick).
    pub tick_direction: i32,
    /// The timestamp of the trade (milliseconds since the UNIX epoch).
    pub timestamp: i64,
    /// Unique (per currency) trade identifier.
    pub trade_id: String,
    /// The sequence number of the trade within instrument.
    pub trade_seq: i64,
    /// Block trade id - when trade was part of a block trade.
    #[serde(default)]
    pub block_trade_id: Option<String>,
    /// Block trade leg count - when trade was part of a block trade.
    #[serde(default)]
    pub block_trade_leg_count: Option<i32>,
    /// ID of the Block RFQ - when trade was part of the Block RFQ.
    #[serde(default)]
    pub block_rfq_id: Option<i64>,
    /// Optional field containing combo instrument name if the trade is a combo trade.
    #[serde(default)]
    pub combo_id: Option<String>,
    /// Optional field containing combo trade identifier if the trade is a combo trade.
    #[serde(default)]
    pub combo_trade_id: Option<String>,
    /// Per-leg trades when this is the parent combo trade.
    #[serde(default)]
    pub legs: Option<Vec<DeribitTradeLeg>>,
}

/// Response wrapper for trades endpoints.
///
/// Contains the trades array and pagination information.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DeribitTradesResponse {
    /// Whether there are more trades available.
    pub has_more: bool,
    /// Array of trade objects.
    pub trades: Vec<DeribitPublicTrade>,
}

/// Expiration strings grouped by instrument kind.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeribitExpirationsByKind {
    /// Future expirations, including `PERPETUAL` when present.
    #[serde(default)]
    pub future: Vec<String>,
    /// Option expirations.
    #[serde(default)]
    pub option: Vec<String>,
    /// Future combo expirations.
    #[serde(default)]
    pub future_combo: Vec<String>,
    /// Option combo expirations.
    #[serde(default)]
    pub option_combo: Vec<String>,
}

/// Response from `public/get_expirations` endpoint.
///
/// Deribit returns a currency-keyed object for concrete or `grouped` currencies,
/// and a direct kind-keyed object for `currency=any`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum DeribitExpirationsResponse {
    /// Expirations keyed by lowercase currency code.
    ByCurrency(AHashMap<String, DeribitExpirationsByKind>),
    /// Expirations returned without currency grouping.
    Expirations(DeribitExpirationsByKind),
}

impl DeribitExpirationsResponse {
    /// Returns expirations for a currency code, or the direct result for `currency=any`.
    #[must_use]
    pub fn expirations_for_currency(&self, currency: &str) -> Option<&DeribitExpirationsByKind> {
        match self {
            Self::ByCurrency(expirations) => {
                let key = currency.to_ascii_lowercase();
                expirations.get(&key)
            }
            Self::Expirations(expirations) => Some(expirations),
        }
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct DeribitFundingRateHistoryEntry {
    pub timestamp: i64,
    #[serde(deserialize_with = "decimal::deserialize_json")]
    pub interest_1h: Decimal,
}

/// Response from `public/get_tradingview_chart_data` endpoint.
///
/// Contains OHLCV data in array format where each array element corresponds
/// to a single candle at the index in the `ticks` array.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DeribitTradingViewChartData {
    /// List of prices at close (one per candle)
    #[serde(deserialize_with = "deserialize_decimal_token_vec_borrowed")]
    pub close: Vec<Decimal>,
    /// List of cost bars (volume in quote currency, one per candle)
    #[serde(deserialize_with = "deserialize_decimal_token_vec_borrowed")]
    pub cost: Vec<Decimal>,
    /// List of highest price levels (one per candle)
    #[serde(deserialize_with = "deserialize_decimal_token_vec_borrowed")]
    pub high: Vec<Decimal>,
    /// List of lowest price levels (one per candle)
    #[serde(deserialize_with = "deserialize_decimal_token_vec_borrowed")]
    pub low: Vec<Decimal>,
    /// List of prices at open (one per candle)
    #[serde(deserialize_with = "deserialize_decimal_token_vec_borrowed")]
    pub open: Vec<Decimal>,
    /// Status of the query: `"ok"` or `"no_data"`
    pub status: String,
    /// Values of the time axis given in milliseconds since UNIX epoch
    pub ticks: Vec<i64>,
    /// List of volume bars (in base currency, one per candle)
    #[serde(deserialize_with = "deserialize_decimal_token_vec_borrowed")]
    pub volume: Vec<Decimal>,
}

/// Response from `public/get_order_book` endpoint.
///
/// Contains the current order book state with bids, asks, and market data.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DeribitOrderBook {
    /// The timestamp of the order book (milliseconds since UNIX epoch)
    pub timestamp: i64,
    /// Unique instrument identifier
    pub instrument_name: String,
    /// List of bids as [price, amount] pairs.
    #[serde(deserialize_with = "deserialize_decimal_token_pairs_borrowed")]
    pub bids: Vec<[Decimal; 2]>,
    /// List of asks as [price, amount] pairs.
    #[serde(deserialize_with = "deserialize_decimal_token_pairs_borrowed")]
    pub asks: Vec<[Decimal; 2]>,
    /// The state of the order book: "open" or "closed"
    pub state: String,
    /// The current best bid price (null if there aren't any bids)
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub best_bid_price: Option<Decimal>,
    /// The current best ask price (null if there aren't any asks)
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub best_ask_price: Option<Decimal>,
    /// The order size of all best bids
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub best_bid_amount: Option<Decimal>,
    /// The order size of all best asks
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub best_ask_amount: Option<Decimal>,
    /// The mark price for the instrument
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub mark_price: Option<Decimal>,
    /// The price for the last trade
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub last_price: Option<Decimal>,
    /// Current index price
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub index_price: Option<Decimal>,
    /// The total amount of outstanding contracts
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub open_interest: Option<Decimal>,
    /// The maximum price for the future
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub max_price: Option<Decimal>,
    /// The minimum price for the future
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub min_price: Option<Decimal>,
    /// Current funding (perpetual only)
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub current_funding: Option<Decimal>,
    /// Funding 8h (perpetual only)
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub funding_8h: Option<Decimal>,
    /// The settlement price for the instrument (when state = open)
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub settlement_price: Option<Decimal>,
    /// The settlement/delivery price for the instrument (when state = closed)
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub delivery_price: Option<Decimal>,
    /// (Only for option) implied volatility for best bid
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub bid_iv: Option<Decimal>,
    /// (Only for option) implied volatility for best ask
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub ask_iv: Option<Decimal>,
    /// (Only for option) implied volatility for mark price
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub mark_iv: Option<Decimal>,
    /// Underlying price for implied volatility calculations (options only)
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub underlying_price: Option<Decimal>,
    /// Name of the underlying future, or `index_price` (options only)
    #[serde(default)]
    pub underlying_index: Option<serde_json::Value>,
    /// Interest rate used in implied volatility calculations (options only)
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub interest_rate: Option<Decimal>,
}

/// Wire DTO for `/public/get_book_summary_by_currency` entries.
///
/// Pure venue payload (no engine timestamps). Convert to the domain
/// [`crate::data_types::DeribitBookSummary`] before emitting custom data.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DeribitBookSummaryRaw {
    /// Unique instrument identifier (e.g. "BTC-28MAR25-90000-C")
    pub instrument_name: String,
    /// The forward/underlying price for implied volatility calculations
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub underlying_price: Option<Decimal>,
    /// Name of the underlying future or index (e.g. "BTC-28MAR25" or "SYN.BTC-28MAR25")
    #[serde(default)]
    pub underlying_index: Option<String>,
    /// Mark price for the instrument
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub mark_price: Option<Decimal>,
    /// Mid price
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub mid_price: Option<Decimal>,
    /// Best bid price
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub bid_price: Option<Decimal>,
    /// Best ask price
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub ask_price: Option<Decimal>,
    /// Last traded price (`last` on the wire)
    #[serde(
        default,
        rename = "last",
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub last_price: Option<Decimal>,
    /// Mark implied volatility (options; may be absent on some product kinds)
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub mark_iv: Option<Decimal>,
    /// Bid implied volatility (options)
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub bid_iv: Option<Decimal>,
    /// Ask implied volatility (options)
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub ask_iv: Option<Decimal>,
    /// Interest rate used in IV calculations (options)
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub interest_rate: Option<Decimal>,
    /// Open interest
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub open_interest: Option<Decimal>,
    /// Open interest value when provided by the venue
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub open_interest_value: Option<Decimal>,
    /// 24h volume in contracts / base units
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub volume: Option<Decimal>,
    /// 24h volume in USD
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub volume_usd: Option<Decimal>,
    /// 24h notional volume
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub volume_notional: Option<Decimal>,
    /// 24h volume in BTC (when provided)
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub volume_btc: Option<Decimal>,
    /// 24h high price
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub high: Option<Decimal>,
    /// 24h low price
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub low: Option<Decimal>,
    /// 24h price change (`price_change` on the wire)
    #[serde(
        default,
        rename = "price_change",
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub price_change: Option<Decimal>,
    /// Estimated delivery price
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub estimated_delivery_price: Option<Decimal>,
    /// Settlement/delivery price when present
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub delivery_price: Option<Decimal>,
    /// Base currency
    #[serde(default)]
    pub base_currency: Option<String>,
    /// Quote currency
    #[serde(default)]
    pub quote_currency: Option<String>,
    /// Book summary snapshot time (milliseconds since UNIX epoch)
    #[serde(default)]
    pub creation_timestamp: i64,
}

#[cfg(test)]
mod book_summary_tests {
    use rstest::rstest;
    use rust_decimal_macros::dec;

    use super::*;

    #[rstest]
    fn test_book_summary_raw_deserializes_full_option_payload() {
        let json = r#"{
            "instrument_name": "BTC-28MAR25-90000-C",
            "underlying_price": 95000.5,
            "underlying_index": "SYN.BTC-28MAR25",
            "mark_price": 0.042,
            "mid_price": 0.041,
            "bid_price": 0.040,
            "ask_price": 0.042,
            "last": 0.0415,
            "mark_iv": 55.2,
            "bid_iv": 54.0,
            "ask_iv": 56.1,
            "interest_rate": 0.0,
            "open_interest": 123.5,
            "volume": 10.0,
            "volume_usd": 950000.0,
            "volume_notional": 10.0,
            "high": 0.05,
            "low": 0.03,
            "price_change": 0.01,
            "estimated_delivery_price": 94900.0,
            "base_currency": "BTC",
            "quote_currency": "USD",
            "creation_timestamp": 1710000000000
        }"#;

        let summary: DeribitBookSummaryRaw = serde_json::from_str(json).unwrap();
        assert_eq!(summary.instrument_name, "BTC-28MAR25-90000-C");
        assert_eq!(summary.underlying_price, Some(dec!(95000.5)));
        assert_eq!(summary.underlying_index.as_deref(), Some("SYN.BTC-28MAR25"));
        assert_eq!(summary.mark_price, Some(dec!(0.042)));
        assert_eq!(summary.last_price, Some(dec!(0.0415)));
        assert_eq!(summary.mark_iv, Some(dec!(55.2)));
        assert_eq!(summary.bid_price, Some(dec!(0.040)));
        assert_eq!(summary.ask_price, Some(dec!(0.042)));
        assert_eq!(summary.open_interest, Some(dec!(123.5)));
        assert_eq!(summary.volume_usd, Some(dec!(950000.0)));
        assert_eq!(summary.price_change, Some(dec!(0.01)));
        assert_eq!(summary.creation_timestamp, 1_710_000_000_000);
    }

    #[rstest]
    fn test_book_summary_raw_deserializes_minimal_payload() {
        let json = r#"{
            "instrument_name": "BTC-28MAR25-90000-C",
            "creation_timestamp": 1710000000000
        }"#;

        let summary: DeribitBookSummaryRaw = serde_json::from_str(json).unwrap();
        assert_eq!(summary.instrument_name, "BTC-28MAR25-90000-C");
        assert!(summary.mark_iv.is_none());
        assert!(summary.open_interest.is_none());
        assert_eq!(summary.creation_timestamp, 1_710_000_000_000);
    }
}

/// Ticker data from `/public/ticker` endpoint.
///
/// Selected option ticker fields are included;
/// serde will ignore the many additional fields returned by the API.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DeribitTicker {
    /// Unique instrument identifier (e.g., "BTC-28FEB26-65000-C")
    pub instrument_name: String,
    /// Underlying price for implied volatility calculations (options only)
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub underlying_price: Option<Decimal>,
    /// Name of the underlying future or index (e.g., "BTC-28MAR25" or "SYN.BTC-28MAR25")
    #[serde(default)]
    pub underlying_index: Option<String>,
}

/// Position data from `/private/get_positions` endpoint.
///
/// Contains information about a single position in a specific instrument.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DeribitPosition {
    /// Unique instrument identifier
    pub instrument_name: Ustr,
    /// Position direction: "buy" (long), "sell" (short), or "zero" (flat)
    pub direction: String,
    /// Signed position size in quote currency for futures and in base currency for options.
    #[serde(
        serialize_with = "decimal::serialize",
        deserialize_with = "deserialize_decimal_token_or_zero_borrowed"
    )]
    pub size: Decimal,
    /// Average entry price
    #[serde(
        serialize_with = "decimal::serialize",
        deserialize_with = "deserialize_decimal_token_or_zero_borrowed"
    )]
    pub average_price: Decimal,
    /// Current mark price
    #[serde(
        serialize_with = "decimal::serialize",
        deserialize_with = "deserialize_decimal_token_or_zero_borrowed"
    )]
    pub mark_price: Decimal,
    /// Current index price
    #[serde(
        default,
        serialize_with = "decimal::serialize_optional",
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub index_price: Option<Decimal>,
    /// Maintenance margin
    #[serde(
        serialize_with = "decimal::serialize",
        deserialize_with = "deserialize_decimal_token_or_zero_borrowed"
    )]
    pub maintenance_margin: Decimal,
    /// Initial margin
    #[serde(
        serialize_with = "decimal::serialize",
        deserialize_with = "deserialize_decimal_token_or_zero_borrowed"
    )]
    pub initial_margin: Decimal,
    /// Current available leverage for a future position (can be fractional)
    #[serde(
        default,
        serialize_with = "decimal::serialize_optional",
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub leverage: Option<Decimal>,
    /// Current unrealized profit/loss
    #[serde(
        serialize_with = "decimal::serialize",
        deserialize_with = "deserialize_decimal_token_or_zero_borrowed"
    )]
    pub floating_profit_loss: Decimal,
    /// Realized profit/loss for this position
    #[serde(
        serialize_with = "decimal::serialize",
        deserialize_with = "deserialize_decimal_token_or_zero_borrowed"
    )]
    pub realized_profit_loss: Decimal,
    /// Total profit/loss (floating + realized)
    #[serde(
        serialize_with = "decimal::serialize",
        deserialize_with = "deserialize_decimal_token_or_zero_borrowed"
    )]
    pub total_profit_loss: Decimal,
    /// Product type: future, option, spot, etc.
    pub kind: DeribitProductType,
    /// Position size in base currency for futures.
    #[serde(
        default,
        serialize_with = "decimal::serialize_optional",
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub size_currency: Option<Decimal>,
    /// Estimated liquidation price
    #[serde(
        default,
        serialize_with = "decimal::serialize_optional",
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub estimated_liquidation_price: Option<Decimal>,
    /// Position delta (for options)
    #[serde(
        default,
        serialize_with = "decimal::serialize_optional",
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub delta: Option<Decimal>,
    /// Position gamma (for options)
    #[serde(
        default,
        serialize_with = "decimal::serialize_optional",
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub gamma: Option<Decimal>,
    /// Position vega (for options)
    #[serde(
        default,
        serialize_with = "decimal::serialize_optional",
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub vega: Option<Decimal>,
    /// Position theta (for options)
    #[serde(
        default,
        serialize_with = "decimal::serialize_optional",
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub theta: Option<Decimal>,
    /// Settlement price (if settled)
    #[serde(
        default,
        serialize_with = "decimal::serialize_optional",
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub settlement_price: Option<Decimal>,
    /// Open orders margin for this position
    #[serde(
        default,
        serialize_with = "decimal::serialize_optional",
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub open_orders_margin: Option<Decimal>,
    /// Average price in USD (for currency-margined contracts)
    #[serde(
        default,
        serialize_with = "decimal::serialize_optional",
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub average_price_usd: Option<Decimal>,
    /// Realized profit loss (session)
    #[serde(
        default,
        serialize_with = "decimal::serialize_optional",
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub realized_profit_loss_session: Option<Decimal>,
    /// Floating profit loss in USD
    #[serde(
        default,
        serialize_with = "decimal::serialize_optional",
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub floating_profit_loss_usd: Option<Decimal>,
}

/// Response wrapper for user trades endpoints.
///
/// Contains the trades array and pagination information.
/// Used by `/private/get_user_trades_by_*` endpoints.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DeribitUserTradesResponse {
    /// Whether there are more trades available.
    pub has_more: bool,
    /// Array of user trade objects.
    pub trades: Vec<crate::websocket::messages::DeribitUserTradeMsg>,
}

#[derive(Deserialize)]
pub(super) struct DeribitFillHistoryPage {
    pub(super) has_more: bool,
    pub(super) trades: Vec<Box<RawValue>>,
}

#[derive(Deserialize)]
pub(super) struct DeribitFillHistoryRow<'a> {
    #[serde(default, deserialize_with = "deserialize_fill_history_field")]
    pub(super) instrument_name: Option<Ustr>,
    #[serde(default, deserialize_with = "deserialize_fill_history_field")]
    pub(super) order_id: Option<String>,
    #[serde(default, deserialize_with = "deserialize_fill_history_field")]
    pub(super) timestamp: Option<u64>,
    #[serde(borrow)]
    pub(super) trade_id: Option<&'a RawValue>,
}

fn deserialize_fill_history_field<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned,
{
    // An independently readable field can still exclude the row from a scoped request
    let raw = <&RawValue>::deserialize(deserializer)?;
    Ok(serde_json::from_str(raw.get()).ok())
}

#[cfg(test)]
mod tests {
    use rstest::rstest;
    use rust_decimal_macros::dec;

    use super::*;

    // One decimal field keeps the error independent of `serde_json/preserve_order` key order
    #[rstest]
    fn test_decimal_fields_reject_value_input() {
        let value = serde_json::json!({ "amount": -1, "instrument_name": "BTC-PERPETUAL" });

        let error = serde_json::from_value::<DeribitComboLeg>(value).unwrap_err();

        assert_eq!(
            error.to_string(),
            r#"invalid type: string "-1", expected raw value"#
        );
    }

    #[rstest]
    fn test_funding_history_rejects_unrepresentable_rate() {
        let rate = "1e-29".parse::<serde_json::Number>().unwrap();
        let json = serde_json::json!({ "timestamp": 1_797_429_600_000_u64, "interest_1h": rate });

        let error =
            serde_json::from_str::<DeribitFundingRateHistoryEntry>(&json.to_string()).unwrap_err();

        assert_eq!(error.classify(), serde_json::error::Category::Data);
    }

    #[rstest]
    #[case::integer(r#""leverage": 50,"#, Some(dec!(50)))]
    #[case::whole_float(r#""leverage": 50.0,"#, Some(dec!(50)))]
    #[case::fractional(r#""leverage": 35.639422,"#, Some(dec!(35.639422)))]
    #[case::null(r#""leverage": null,"#, None)]
    #[case::missing("", None)]
    fn test_deserialize_position_leverage(#[case] field: &str, #[case] expected: Option<Decimal>) {
        let json = format!(
            r#"{{
                "average_price": 7440.18,
                "direction": "buy",
                "floating_profit_loss": 0,
                "initial_margin": 0.000197283,
                "instrument_name": "BTC-PERPETUAL",
                "kind": "future",
                {field}
                "maintenance_margin": 0.000143783,
                "mark_price": 7476.65,
                "realized_profit_loss": -9e-9,
                "size": 50,
                "total_profit_loss": 0.000032781
            }}"#
        );

        let position: DeribitPosition = serde_json::from_str(&json).unwrap();

        assert_eq!(position.leverage, expected);
    }

    #[rstest]
    fn test_deserialize_public_trade_with_empty_mark_and_index_price() {
        let json = r#"{
            "amount": 1.0,
            "direction": "sell",
            "index_price": "",
            "instrument_name": "ETH-PERPETUAL",
            "mark_price": "",
            "price": 2968.3,
            "tick_direction": 0,
            "timestamp": 1766332040636,
            "trade_id": "ETH-123",
            "trade_seq": 1
        }"#;

        let trade: DeribitPublicTrade = serde_json::from_str(json).unwrap();
        assert_eq!(trade.index_price, None);
        assert_eq!(trade.mark_price, None);
        assert_eq!(trade.price, dec!(2968.3));
    }

    #[rstest]
    fn test_deserialize_public_trade_with_missing_mark_and_index_price() {
        let json = r#"{
            "amount": 1.0,
            "direction": "sell",
            "instrument_name": "ETH-PERPETUAL",
            "price": 2968.3,
            "tick_direction": 0,
            "timestamp": 1766332040636,
            "trade_id": "ETH-123",
            "trade_seq": 1
        }"#;

        let trade: DeribitPublicTrade = serde_json::from_str(json).unwrap();
        assert_eq!(trade.index_price, None);
        assert_eq!(trade.mark_price, None);
    }

    #[rstest]
    fn test_deserialize_public_trade_with_present_mark_and_index_price() {
        let json = r#"{
            "amount": 1.0,
            "direction": "sell",
            "index_price": 2967.73,
            "instrument_name": "ETH-PERPETUAL",
            "mark_price": 2968.01,
            "price": 2968.3,
            "tick_direction": 0,
            "timestamp": 1766332040636,
            "trade_id": "ETH-123",
            "trade_seq": 1
        }"#;

        let trade: DeribitPublicTrade = serde_json::from_str(json).unwrap();
        assert_eq!(trade.index_price, Some(dec!(2967.73)));
        assert_eq!(trade.mark_price, Some(dec!(2968.01)));
    }

    #[rstest]
    fn test_deserialize_expirations_currency_keyed_response() {
        let json = r#"{
            "btc": {
                "option": ["20MAY26", "26JUN26"],
                "future": ["20MAY26", "PERPETUAL"]
            }
        }"#;

        let response: DeribitExpirationsResponse = serde_json::from_str(json).unwrap();
        let expirations = response.expirations_for_currency("BTC").unwrap();
        assert_eq!(expirations.option, vec!["20MAY26", "26JUN26"]);
        assert_eq!(expirations.future, vec!["20MAY26", "PERPETUAL"]);
    }

    #[rstest]
    fn test_deserialize_expirations_direct_response() {
        let json = r#"{
            "option": ["20MAY26", "26JUN26"],
            "future": ["20MAY26", "PERPETUAL"]
        }"#;

        let response: DeribitExpirationsResponse = serde_json::from_str(json).unwrap();
        let expirations = response.expirations_for_currency("any").unwrap();
        assert_eq!(expirations.option, vec!["20MAY26", "26JUN26"]);
        assert_eq!(expirations.future, vec!["20MAY26", "PERPETUAL"]);
    }
}
