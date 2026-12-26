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

//! Builder types for Bybit REST query parameters and filters.

use derive_builder::Builder;
#[cfg(test)]
use nautilus_core::string::secret::REDACTED;
use nautilus_core::string::secret::SecretString;
use serde::{Deserialize, Serialize};
use zeroize::Zeroize;

use crate::common::{
    enums::{
        BybitAccountType, BybitBboSideType, BybitExecType, BybitInstrumentStatus,
        BybitKlineInterval, BybitMarginMode, BybitMarketUnit, BybitOpenOnly, BybitOptionType,
        BybitOrderFilter, BybitOrderSide, BybitOrderSmpType, BybitOrderStatus, BybitOrderType,
        BybitPositionIdx, BybitPositionMode, BybitProductType, BybitStopOrderType,
        BybitTimeInForce, BybitTpSlMode, BybitTriggerDirection, BybitTriggerType,
        BybitWithdrawAccountType, BybitWithdrawFeeType, BybitWithdrawForceChain, BybitWithdrawType,
    },
    parse::opt_bool_as_int,
};

/// Query parameters for `GET /v5/market/instruments-info`.
///
/// # References
/// - <https://bybit-exchange.github.io/docs/v5/market/instrument>
#[derive(Clone, Debug, Default, Serialize, Deserialize, Builder)]
#[serde(rename_all = "camelCase")]
#[builder(default)]
#[builder(setter(into))]
pub struct BybitInstrumentsInfoParams {
    pub category: BybitProductType,
    #[builder(setter(strip_option))]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    #[builder(setter(strip_option))]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<BybitInstrumentStatus>,
    #[builder(setter(strip_option))]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_coin: Option<String>,
    #[builder(setter(strip_option))]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    #[builder(setter(strip_option))]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

/// Query parameters for `GET /v5/market/tickers`.
///
/// # References
/// - <https://bybit-exchange.github.io/docs/v5/market/tickers>
#[derive(Clone, Debug, Default, Serialize, Deserialize, Builder)]
#[serde(rename_all = "camelCase")]
#[builder(default)]
#[builder(setter(into))]
pub struct BybitTickersParams {
    pub category: BybitProductType,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option))]
    pub symbol: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option))]
    pub base_coin: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option))]
    pub exp_date: Option<String>,
}

/// Query parameters for `GET /v5/market/kline`.
///
/// # References
/// - <https://bybit-exchange.github.io/docs/v5/market/kline>
#[derive(Clone, Debug, Serialize, Deserialize, Builder)]
#[serde(rename_all = "camelCase")]
#[builder(setter(into, strip_option), default)]
pub struct BybitKlinesParams {
    pub category: BybitProductType,
    pub symbol: String,
    pub interval: BybitKlineInterval,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

impl Default for BybitKlinesParams {
    fn default() -> Self {
        Self {
            category: BybitProductType::Linear,
            symbol: String::new(),
            interval: BybitKlineInterval::Minute1,
            start: None,
            end: None,
            limit: None,
        }
    }
}

/// Query parameters for `GET /v5/market/recent-trade`.
///
/// # References
/// - <https://bybit-exchange.github.io/docs/v5/market/recent-trade>
#[derive(Clone, Debug, Serialize, Deserialize, Builder)]
#[serde(rename_all = "camelCase")]
#[builder(setter(into, strip_option), default)]
pub struct BybitTradesParams {
    pub category: BybitProductType,
    pub symbol: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_coin: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub option_type: Option<BybitOptionType>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

impl Default for BybitTradesParams {
    fn default() -> Self {
        Self {
            category: BybitProductType::Linear,
            symbol: String::new(),
            base_coin: None,
            option_type: None,
            limit: None,
        }
    }
}

/// Query parameters for `GET /v5/market/funding/history`.
///
/// # References
/// - <https://bybit-exchange.github.io/docs/v5/market/history-fund-rate>
#[derive(Clone, Debug, Serialize, Deserialize, Builder)]
#[serde(rename_all = "camelCase")]
#[builder(setter(into, strip_option), default)]
pub struct BybitFundingParams {
    pub category: BybitProductType,
    pub symbol: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_time: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_time: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

impl Default for BybitFundingParams {
    fn default() -> Self {
        Self {
            category: BybitProductType::Linear,
            symbol: String::new(),
            start_time: None,
            end_time: None,
            limit: None,
        }
    }
}

/// Query parameters for `GET /v5/market/orderbook`.
///
/// # References
/// - <https://bybit-exchange.github.io/docs/v5/market/orderbook>
#[derive(Clone, Debug, Serialize, Deserialize, Builder)]
#[builder(setter(into, strip_option), default)]
pub struct BybitOrderbookParams {
    pub category: BybitProductType,
    pub symbol: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

impl Default for BybitOrderbookParams {
    fn default() -> Self {
        Self {
            category: BybitProductType::Linear,
            symbol: String::new(),
            limit: None,
        }
    }
}

/// Query parameters for `GET /v5/asset/coin/query-info`.
///
/// # References
/// - <https://bybit-exchange.github.io/docs/v5/asset/coin-info>
#[derive(Clone, Debug, Default, Serialize, Deserialize, Builder)]
#[serde(rename_all = "camelCase")]
#[builder(default)]
#[builder(setter(into))]
pub struct BybitCoinInfoParams {
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option))]
    pub coin: Option<String>,
}

/// Query parameters for `GET /v5/account/fee-rate`.
///
/// # References
/// - <https://bybit-exchange.github.io/docs/v5/account/fee-rate>
#[derive(Clone, Debug, Default, Serialize, Deserialize, Builder)]
#[serde(rename_all = "camelCase")]
#[builder(default)]
#[builder(setter(into))]
pub struct BybitFeeRateParams {
    pub category: BybitProductType,
    #[builder(setter(strip_option))]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    #[builder(setter(strip_option))]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_coin: Option<String>,
}

/// Query parameters for `GET /v5/account/wallet-balance`.
///
/// # References
/// - <https://bybit-exchange.github.io/docs/v5/account/wallet-balance>
#[derive(Clone, Debug, Serialize, Deserialize, Builder)]
#[serde(rename_all = "camelCase")]
pub struct BybitWalletBalanceParams {
    pub account_type: BybitAccountType,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option))]
    pub coin: Option<String>,
}

/// Query parameters for `GET /v5/position/list`.
///
/// # References
/// - <https://bybit-exchange.github.io/docs/v5/position>
#[derive(Clone, Debug, Default, Serialize, Deserialize, Builder)]
#[serde(rename_all = "camelCase")]
#[builder(default)]
#[builder(setter(into))]
pub struct BybitPositionListParams {
    pub category: BybitProductType,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option))]
    pub symbol: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option))]
    pub base_coin: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option))]
    pub settle_coin: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option))]
    pub limit: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option))]
    pub cursor: Option<String>,
}

/// Body parameters for `POST /v5/account/set-margin-mode`.
///
/// # References
/// - <https://bybit-exchange.github.io/docs/v5/account/set-margin-mode>
#[derive(Clone, Debug, Serialize, Deserialize, Builder)]
#[serde(rename_all = "camelCase")]
pub struct BybitSetMarginModeParams {
    pub set_margin_mode: BybitMarginMode,
}

/// Body parameters for `POST /v5/position/set-leverage`.
///
/// # References
/// - <https://bybit-exchange.github.io/docs/v5/position/leverage>
#[derive(Clone, Debug, Serialize, Deserialize, Builder)]
#[serde(rename_all = "camelCase")]
pub struct BybitSetLeverageParams {
    pub category: BybitProductType,
    pub symbol: String,
    pub buy_leverage: String,
    pub sell_leverage: String,
}

/// Body parameters for `POST /v5/position/switch-mode`.
///
/// # References
/// - <https://bybit-exchange.github.io/docs/v5/position/position-mode>
#[derive(Clone, Debug, Serialize, Deserialize, Builder)]
#[serde(rename_all = "camelCase")]
pub struct BybitSwitchModeParams {
    pub category: BybitProductType,
    #[builder(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option))]
    pub symbol: Option<String>,
    #[builder(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option))]
    pub coin: Option<String>,
    pub mode: BybitPositionMode,
}

/// Body parameters for `POST /v5/position/trading-stop`.
///
/// # References
/// - <https://bybit-exchange.github.io/docs/v5/position/trading-stop>
#[derive(Clone, Debug, Serialize, Deserialize, Builder)]
#[serde(rename_all = "camelCase")]
pub struct BybitSetTradingStopParams {
    pub category: BybitProductType,
    pub symbol: String,
    pub position_idx: BybitPositionIdx,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub take_profit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_loss: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trailing_stop: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tp_trigger_by: Option<BybitTriggerType>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sl_trigger_by: Option<BybitTriggerType>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_price: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tpsl_mode: Option<BybitTpSlMode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tp_size: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sl_size: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tp_limit_price: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sl_limit_price: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tp_order_type: Option<BybitOrderType>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sl_order_type: Option<BybitOrderType>,
}

/// Body parameters for `POST /v5/account/borrow`.
///
/// # References
///
/// - <https://bybit-exchange.github.io/docs/v5/account/borrow>
#[derive(Clone, Debug, Serialize, Deserialize, Builder)]
#[serde(rename_all = "camelCase")]
pub struct BybitBorrowParams {
    pub coin: String,
    pub amount: String,
}

/// Body parameters for `POST /v5/account/no-convert-repay`.
///
/// # References
///
/// - <https://bybit-exchange.github.io/docs/v5/account/no-convert-repay>
#[derive(Clone, Debug, Serialize, Deserialize, Builder)]
#[serde(rename_all = "camelCase")]
pub struct BybitNoConvertRepayParams {
    pub coin: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option), default)]
    pub amount: Option<String>,
}

/// Body parameters for `POST /v5/account/repay`.
///
/// # References
///
/// - <https://bybit-exchange.github.io/docs/v5/account/repay>
#[derive(Clone, Debug, Serialize, Deserialize, Builder)]
#[serde(rename_all = "camelCase")]
pub struct BybitRepayParams {
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option), default)]
    pub coin: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option), default)]
    pub amount: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option), default)]
    pub repayment_type: Option<String>,
}

/// Body parameters for `POST /v5/asset/withdraw/create`.
///
/// # References
///
/// - <https://bybit-exchange.github.io/docs/v5/asset/withdraw>
#[derive(Clone, Debug, Serialize, Deserialize, Builder)]
#[serde(rename_all = "camelCase")]
pub struct BybitWithdrawParams {
    pub coin: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option), default)]
    pub chain: Option<String>,
    pub address: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option), default)]
    pub tag: Option<String>,
    pub amount: String,
    pub timestamp: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option), default)]
    pub force_chain: Option<BybitWithdrawForceChain>,
    pub account_type: BybitWithdrawAccountType,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option), default)]
    pub fee_type: Option<BybitWithdrawFeeType>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option), default)]
    pub request_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option), default)]
    pub questionnaire: Option<String>,
}

/// Query parameters for `GET /v5/asset/withdraw/query-record`.
///
/// # References
///
/// - <https://bybit-exchange.github.io/docs/v5/asset/withdraw/withdraw-record>
#[derive(Clone, Debug, Default, Serialize, Deserialize, Builder)]
#[serde(rename_all = "camelCase")]
#[builder(default)]
pub struct BybitWithdrawalRecordsParams {
    #[serde(rename = "withdrawID", skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option))]
    pub withdraw_id: Option<String>,
    #[serde(rename = "txID", skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option))]
    pub tx_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option))]
    pub coin: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option))]
    pub withdraw_type: Option<BybitWithdrawType>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option))]
    pub start_time: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option))]
    pub end_time: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option))]
    pub limit: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option))]
    pub cursor: Option<String>,
}

/// Query parameters for `GET /v5/account/transaction-log`.
///
/// Without `start_time` and `end_time` Bybit returns the last 24 hours. With only one of them it
/// returns the 24 hours from `start_time` or up to `end_time`. With both, the window must not
/// exceed 7 days.
///
/// # References
///
/// - <https://bybit-exchange.github.io/docs/v5/account/transaction-log>
#[derive(Clone, Debug, Deserialize, Serialize, Default, Builder)]
#[serde(rename_all = "camelCase")]
#[builder(default)]
pub struct BybitTransactionLogParams {
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option))]
    pub account_type: Option<BybitAccountType>,
    /// Filters by product category. Bybit documents more categories than [`BybitProductType`]
    /// covers; entries of those come back only without a category filter.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option))]
    pub category: Option<BybitProductType>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option))]
    pub currency: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option))]
    pub base_coin: Option<String>,
    /// The transaction type, such as `TRADE`, `SETTLEMENT` or `TRANSFER_IN`.
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option))]
    pub transaction_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option))]
    pub trans_sub_type: Option<String>,
    /// Window start in UNIX milliseconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option))]
    pub start_time: Option<i64>,
    /// Window end in UNIX milliseconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option))]
    pub end_time: Option<i64>,
    /// Page size, 1 to 50 (Bybit's default is 20).
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option))]
    pub limit: Option<u32>,
    /// A `nextPageCursor` exactly as Bybit returned it.
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_page_cursor"
    )]
    #[builder(setter(strip_option))]
    pub cursor: Option<String>,
}

/// Serializes a page cursor so the query carries it exactly as Bybit returned it.
///
/// Bybit returns `nextPageCursor` already percent-encoded (for example `21963%3A1%2C14954%3A1`)
/// and its official SDKs append the token to the query unchanged. The query encoder escapes `%`
/// again, so the token is decoded first and the encoder restores it. Only a token the encoder
/// reproduces byte for byte is accepted, such as one with uppercase escapes and no raw delimiters.
/// Any other token is refused rather than sent in a rewritten form, which would no longer be the
/// token Bybit issued and could name the same page as a different-looking cursor.
fn serialize_page_cursor<S>(cursor: &Option<String>, serializer: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    use serde::ser::Error;

    let Some(cursor) = cursor else {
        return serializer.serialize_none();
    };
    let query = format!("cursor={cursor}");
    let decoded: Vec<(String, String)> =
        serde_urlencoded::from_str(&query).map_err(S::Error::custom)?;

    match decoded.as_slice() {
        [(_, token)]
            if serde_urlencoded::to_string([("cursor", token)])
                .is_ok_and(|encoded| encoded == query) =>
        {
            serializer.serialize_str(token)
        }
        _ => Err(S::Error::custom(format!(
            "page cursor {cursor:?} is not in the canonical percent-encoded form"
        ))),
    }
}

/// Order entry payload for `POST /v5/order/create-batch`.
///
/// # References
/// - <https://bybit-exchange.github.io/docs/v5/order/batch-place>
#[derive(Clone, Debug, Serialize, Deserialize, Builder)]
#[serde(rename_all = "camelCase")]
pub struct BybitBatchPlaceOrderEntry {
    pub symbol: String,
    #[builder(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_leverage: Option<i32>,
    pub side: BybitOrderSide,
    pub order_type: BybitOrderType,
    pub qty: String,
    #[builder(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub price: Option<String>,
    #[builder(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub market_unit: Option<BybitMarketUnit>,
    #[builder(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trigger_direction: Option<BybitTriggerDirection>,
    #[builder(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_filter: Option<BybitOrderFilter>,
    #[builder(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trigger_price: Option<String>,
    #[builder(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trigger_by: Option<BybitTriggerType>,
    #[builder(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_iv: Option<String>,
    #[builder(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub time_in_force: Option<BybitTimeInForce>,
    #[builder(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub position_idx: Option<BybitPositionIdx>,
    #[builder(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option))]
    pub order_link_id: Option<String>,
    #[builder(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub take_profit: Option<String>,
    #[builder(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_loss: Option<String>,
    #[builder(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tp_trigger_by: Option<BybitTriggerType>,
    #[builder(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sl_trigger_by: Option<BybitTriggerType>,
    #[builder(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reduce_only: Option<bool>,
    #[builder(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub close_on_trigger: Option<bool>,
    #[builder(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub smp_type: Option<BybitOrderSmpType>,
    #[builder(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mmp: Option<bool>,
    #[builder(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tpsl_mode: Option<BybitTpSlMode>,
    #[builder(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tp_limit_price: Option<String>,
    #[builder(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sl_limit_price: Option<String>,
    #[builder(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tp_order_type: Option<BybitOrderType>,
    #[builder(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sl_order_type: Option<BybitOrderType>,
    #[builder(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bbo_side_type: Option<BybitBboSideType>,
    #[builder(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bbo_level: Option<String>,
}

/// Body parameters for `POST /v5/order/create-batch`.
///
/// # References
/// - <https://bybit-exchange.github.io/docs/v5/order/batch-place>
#[derive(Clone, Debug, Serialize, Deserialize, Builder)]
#[serde(rename_all = "camelCase")]
pub struct BybitBatchPlaceOrderParams {
    pub category: BybitProductType,
    pub request: Vec<BybitBatchPlaceOrderEntry>,
}

/// Native TP/SL and option-specific fields that map onto the `POST /v5/order/create` entry.
///
/// Bundled to keep the `submit_order` signature manageable, and to give the demo HTTP path
/// access to the same fields the mainnet WS path supports via
/// [`crate::websocket::messages::BybitWsPlaceOrderParams`]. All fields are optional; populated
/// fields are written onto the entry builder as-is. `tpsl_mode` defaults to `Full` upstream when
/// only `take_profit` / `stop_loss` are set without an explicit mode.
///
/// `tp_trigger_price` / `sl_trigger_price` are intentionally absent: the create-order entry does
/// not carry them (the mainnet WS Trade API does, via separate fields).
#[derive(Clone, Debug, Default)]
pub struct BybitNativeTpSlParams {
    pub take_profit: Option<String>,
    pub stop_loss: Option<String>,
    pub tp_trigger_by: Option<BybitTriggerType>,
    pub sl_trigger_by: Option<BybitTriggerType>,
    pub tp_order_type: Option<BybitOrderType>,
    pub sl_order_type: Option<BybitOrderType>,
    pub tp_limit_price: Option<String>,
    pub sl_limit_price: Option<String>,
    pub tpsl_mode: Option<BybitTpSlMode>,
    pub close_on_trigger: Option<bool>,
    pub order_iv: Option<String>,
    pub mmp: Option<bool>,
}

impl BybitNativeTpSlParams {
    /// Returns `true` if no TP/SL or option-specific field is set.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.take_profit.is_none()
            && self.stop_loss.is_none()
            && self.tp_trigger_by.is_none()
            && self.sl_trigger_by.is_none()
            && self.tp_order_type.is_none()
            && self.sl_order_type.is_none()
            && self.tp_limit_price.is_none()
            && self.sl_limit_price.is_none()
            && self.tpsl_mode.is_none()
            && self.close_on_trigger.is_none()
            && self.order_iv.is_none()
            && self.mmp.is_none()
    }
}

/// Body parameters for `POST /v5/order/create`.
///
/// # References
/// - <https://bybit-exchange.github.io/docs/v5/order/create-order>
#[derive(Clone, Debug, Serialize, Deserialize, Builder)]
#[serde(rename_all = "camelCase")]
pub struct BybitPlaceOrderParams {
    #[serde(flatten)]
    pub order: BybitBatchPlaceOrderEntry,
    pub category: BybitProductType,
    #[builder(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub slippage_tolerance_type: Option<String>,
    #[builder(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub slippage_tolerance: Option<String>,
}

/// Amend entry for `POST /v5/order/amend-batch`.
///
/// # References
/// - <https://bybit-exchange.github.io/docs/v5/order/batch-amend>
#[derive(Clone, Debug, Serialize, Deserialize, Builder)]
#[serde(rename_all = "camelCase")]
pub struct BybitBatchAmendOrderEntry {
    pub symbol: String,
    #[builder(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option))]
    pub order_id: Option<String>,
    #[builder(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option))]
    pub order_link_id: Option<String>,
    #[builder(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_iv: Option<String>,
    #[builder(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trigger_price: Option<String>,
    #[builder(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub qty: Option<String>,
    #[builder(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub price: Option<String>,
    #[builder(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tpsl_mode: Option<BybitTpSlMode>,
    #[builder(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub take_profit: Option<String>,
    #[builder(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_loss: Option<String>,
    #[builder(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tp_trigger_by: Option<BybitTriggerType>,
    #[builder(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sl_trigger_by: Option<BybitTriggerType>,
    #[builder(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trigger_by: Option<BybitTriggerType>,
    #[builder(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tp_limit_price: Option<String>,
    #[builder(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sl_limit_price: Option<String>,
}

/// Body parameters for `POST /v5/order/amend-batch`.
///
/// # References
/// - <https://bybit-exchange.github.io/docs/v5/order/batch-amend>
#[derive(Clone, Debug, Serialize, Deserialize, Builder)]
#[serde(rename_all = "camelCase")]
pub struct BybitBatchAmendOrderParams {
    pub category: BybitProductType,
    pub request: Vec<BybitBatchAmendOrderEntry>,
}

/// Body parameters for `POST /v5/order/amend`.
///
/// # References
/// - <https://bybit-exchange.github.io/docs/v5/order/amend-order>
#[derive(Clone, Debug, Serialize, Deserialize, Builder)]
#[serde(rename_all = "camelCase")]
pub struct BybitAmendOrderParams {
    #[serde(flatten)]
    pub order: BybitBatchAmendOrderEntry,
    pub category: BybitProductType,
}

/// Cancel entry for `POST /v5/order/cancel-batch`.
///
/// # References
/// - <https://bybit-exchange.github.io/docs/v5/order/batch-cancel>
#[derive(Clone, Debug, Serialize, Deserialize, Builder)]
#[serde(rename_all = "camelCase")]
pub struct BybitBatchCancelOrderEntry {
    pub symbol: String,
    #[builder(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option))]
    pub order_id: Option<String>,
    #[builder(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option))]
    pub order_link_id: Option<String>,
    #[builder(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_filter: Option<BybitOrderFilter>,
}

/// Body parameters for `POST /v5/order/cancel-batch`.
///
/// # References
/// - <https://bybit-exchange.github.io/docs/v5/order/batch-cancel>
#[derive(Clone, Debug, Serialize, Deserialize, Builder)]
#[serde(rename_all = "camelCase")]
pub struct BybitBatchCancelOrderParams {
    pub category: BybitProductType,
    pub request: Vec<BybitBatchCancelOrderEntry>,
}

/// Body parameters for `POST /v5/order/cancel`.
///
/// # References
/// - <https://bybit-exchange.github.io/docs/v5/order/cancel-order>
#[derive(Clone, Debug, Serialize, Deserialize, Builder)]
#[serde(rename_all = "camelCase")]
pub struct BybitCancelOrderParams {
    #[serde(flatten)]
    pub order: BybitBatchCancelOrderEntry,
    pub category: BybitProductType,
}

/// Body parameters for `POST /v5/order/cancel-all`.
///
/// # References
/// - <https://bybit-exchange.github.io/docs/v5/order/cancel-all>
#[derive(Clone, Debug, Default, Serialize, Deserialize, Builder)]
#[serde(rename_all = "camelCase")]
#[builder(default)]
#[builder(setter(into))]
pub struct BybitCancelAllOrdersParams {
    pub category: BybitProductType,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option))]
    pub symbol: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option))]
    pub base_coin: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option))]
    pub settle_coin: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option))]
    pub order_filter: Option<BybitOrderFilter>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option))]
    pub stop_order_type: Option<BybitStopOrderType>,
}

/// Query parameters for `GET /v5/order/realtime`.
///
/// # References
/// - <https://bybit-exchange.github.io/docs/v5/order/open-order>
#[derive(Clone, Debug, Default, Serialize, Deserialize, Builder)]
#[serde(rename_all = "camelCase")]
#[builder(default)]
#[builder(setter(into))]
pub struct BybitOpenOrdersParams {
    pub category: BybitProductType,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option))]
    pub symbol: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option))]
    pub base_coin: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option))]
    pub settle_coin: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option))]
    pub order_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option))]
    pub order_link_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option))]
    pub open_only: Option<BybitOpenOnly>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option))]
    pub order_filter: Option<BybitOrderFilter>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option))]
    pub limit: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option))]
    pub cursor: Option<String>,
}

/// Query parameters for `GET /v5/order/history`.
///
/// # References
/// - <https://bybit-exchange.github.io/docs/v5/order/order-list>
#[derive(Clone, Debug, Default, Serialize, Deserialize, Builder)]
#[serde(rename_all = "camelCase")]
#[builder(default)]
#[builder(setter(into))]
pub struct BybitOrderHistoryParams {
    pub category: BybitProductType,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option))]
    pub symbol: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option))]
    pub base_coin: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option))]
    pub settle_coin: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option))]
    pub order_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option))]
    pub order_link_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option))]
    pub open_only: Option<BybitOpenOnly>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option))]
    pub order_filter: Option<BybitOrderFilter>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option))]
    pub order_status: Option<BybitOrderStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option))]
    pub start_time: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(rename = "endTime")]
    #[builder(setter(strip_option))]
    pub end_time: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option))]
    pub limit: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option))]
    pub cursor: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct BybitTerminalOrderHistoryParams<'a> {
    #[serde(flatten)]
    pub(crate) history: &'a BybitOrderHistoryParams,
    pub(crate) order_status: &'static str,
}

/// Query parameters for `GET /v5/execution/list`.
///
/// # References
/// - <https://bybit-exchange.github.io/docs/v5/order/execution>
#[derive(Clone, Debug, Default, Serialize, Deserialize, Builder)]
#[serde(rename_all = "camelCase")]
#[builder(default)]
#[builder(setter(into))]
pub struct BybitTradeHistoryParams {
    pub category: BybitProductType,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option))]
    pub symbol: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option))]
    pub base_coin: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option))]
    pub order_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option))]
    pub order_link_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option))]
    pub start_time: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(rename = "endTime")]
    #[builder(setter(strip_option))]
    pub end_time: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option))]
    pub exec_type: Option<BybitExecType>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option))]
    pub limit: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option))]
    pub cursor: Option<String>,
}

/// Request-side permissions for API-key update endpoints (`PascalCase`).
///
/// Serialization omits unset categories and preserves explicit empty arrays.
/// See [`crate::http::models::BybitApiKeyPermissions`] for response permissions.
///
/// Callers set only the categories documented for the endpoint. With [`BybitUpdateSubApiParams`],
/// follow the [subaccount request parameters](https://bybit-exchange.github.io/docs/v5/user/modify-sub-apikey#request-parameters)
/// and include any other permissions to retain. For self-updates, the signing key needs Account
/// Transfer or Sub Member Transfer permission.
///
/// Bybit Pay Orders applies to standard subaccounts (`memberType=1` in the subaccount list)
/// whose master UID is on the Bybit Pay allowlist. Set `read_only(true)` to send `readOnly=1` and
/// use `FiatBitPay` with `["FaitPayOrder"]` to grant the permission or `[]` to revoke it.
///
/// `Compliance` applies to Bybit Global read-write master keys. When changing other permission
/// categories, include the current list to retain the grant. An empty list revokes it. Revoke the
/// grant before switching the key to read-only. Omit `permissions` on [`BybitUpdateMasterApiParams`]
/// to leave permissions unchanged.
///
/// # References
/// - <https://bybit-exchange.github.io/docs/v5/user/modify-sub-apikey>
/// - <https://bybit-exchange.github.io/docs/v5/user/modify-master-apikey>
#[derive(Clone, Debug, Default, Serialize, Deserialize, Builder)]
#[serde(rename_all = "PascalCase")]
#[builder(default)]
#[builder(setter(into, strip_option))]
pub struct BybitApiKeyPermissionUpdate {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub contract_trade: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spot: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wallet: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub options: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub derivatives: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exchange: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub earn: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub affiliate: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub block_trade: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub copy_trading: Option<Vec<String>>,
    // Bybit ships this key uppercase (`"NFT"`); the struct-level PascalCase
    // rule would otherwise emit `"Nft"` and the venue would ignore the field.
    #[serde(rename = "NFT", skip_serializing_if = "Option::is_none")]
    pub nft: Option<Vec<String>>,
    // Bybit uses `"FiatP2P"` - PascalCase rename would emit `"FiatP2p"`.
    #[serde(rename = "FiatP2P", skip_serializing_if = "Option::is_none")]
    pub fiat_p2p: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fiat_bybit_pay: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fiat_bit_pay: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fiat_convert_broker: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bit_card: Option<Vec<String>>,
    // Bybit uses `"ByXPost"` - PascalCase rename would emit `"ByxPost"`.
    #[serde(rename = "ByXPost", skip_serializing_if = "Option::is_none")]
    pub byx_post: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compliance: Option<Vec<String>>,
}

/// Body parameters for `POST /v5/user/update-sub-api`.
///
/// `api_key` is only required when a master key is editing a sub-account key;
/// it is omitted when a sub key edits itself.
///
/// # References
/// - <https://bybit-exchange.github.io/docs/v5/user/modify-sub-apikey>
#[derive(Clone, Debug, Default, Serialize, Deserialize, Builder)]
#[serde(rename_all = "camelCase")]
#[builder(setter(into))]
pub struct BybitUpdateSubApiParams {
    #[builder(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option))]
    pub api_key: Option<SecretString>,
    // Bybit accepts `readOnly` as a 0/1 integer on the wire; the builder takes
    // a `bool` and `opt_bool_as_int` serializes it to match.
    #[builder(default)]
    #[serde(skip_serializing_if = "Option::is_none", with = "opt_bool_as_int")]
    #[builder(setter(strip_option))]
    pub read_only: Option<bool>,
    #[builder(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option))]
    pub ips: Option<String>,
    #[builder(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option))]
    pub permissions: Option<BybitApiKeyPermissionUpdate>,
}

impl Zeroize for BybitUpdateSubApiParams {
    fn zeroize(&mut self) {
        self.api_key.zeroize();
    }
}

/// Body parameters for `POST /v5/user/update-api`.
///
/// Can only modify the caller's own master key.
///
/// The official request parameter table lists only `readOnly` and
/// `permissions`; `ips` appears in the response but is not a request field,
/// so it is deliberately excluded here.
///
/// # References
/// - <https://bybit-exchange.github.io/docs/v5/user/modify-master-apikey>
#[derive(Clone, Debug, Default, Serialize, Deserialize, Builder)]
#[serde(rename_all = "camelCase")]
#[builder(default)]
#[builder(setter(into))]
pub struct BybitUpdateMasterApiParams {
    #[serde(skip_serializing_if = "Option::is_none", with = "opt_bool_as_int")]
    #[builder(setter(strip_option))]
    pub read_only: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option))]
    pub permissions: Option<BybitApiKeyPermissionUpdate>,
}

/// Query parameters for cursor-paginated sub-account listings.
///
/// Shared by `GET /v5/user/submembers` and `GET /v5/user/escrow_sub_members`,
/// which take the same pagination shape (`pageSize` up to 100 plus
/// `nextCursor`). Bybit documents `pageSize` as a string, but the URL encoder
/// serializes any numeric value as text anyway, so `u32` is used on the Rust
/// side for compile-time type safety.
///
/// # References
/// - <https://bybit-exchange.github.io/docs/v5/user/page-subuid>
/// - <https://bybit-exchange.github.io/docs/v5/user/fund-subuid-list>
#[derive(Clone, Debug, Default, Serialize, Deserialize, Builder)]
#[serde(rename_all = "camelCase")]
#[builder(default)]
#[builder(setter(into))]
pub struct BybitSubMembersPageParams {
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option))]
    pub page_size: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option))]
    pub next_cursor: Option<String>,
}

/// Query parameters for `GET /v5/user/sub-apikeys`.
///
/// `sub_member_id` is required, so this struct intentionally does not carry
/// `#[builder(default)]`; the generated builder returns `Err` when the field
/// is missing, matching the convention used by `BybitBorrowParams`.
///
/// # References
/// - <https://bybit-exchange.github.io/docs/v5/user/list-sub-apikeys>
#[derive(Clone, Debug, Serialize, Deserialize, Builder)]
#[serde(rename_all = "camelCase")]
#[builder(setter(into))]
pub struct BybitSubApiKeysParams {
    pub sub_member_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option), default)]
    pub limit: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(setter(strip_option), default)]
    pub cursor: Option<String>,
}

#[cfg(test)]
mod tests {
    use rstest::rstest;
    use serde_json::json;
    use zeroize::Zeroize;

    use super::*;

    #[rstest]
    fn test_update_sub_api_preserves_wire_value_and_redacts_debug() {
        let mut params = BybitUpdateSubApiParamsBuilder::default()
            .api_key("sub-api-key-secret".to_string())
            .read_only(true)
            .build()
            .unwrap();

        let value = serde_json::to_value(&params).unwrap();
        let debug = format!("{params:?}");

        assert_eq!(value["apiKey"], "sub-api-key-secret");
        assert_eq!(value["readOnly"], 1);
        assert!(debug.contains(REDACTED));
        assert!(!debug.contains("sub-api-key-secret"));

        params.zeroize();
        assert!(params.api_key.is_none());
    }

    #[rstest]
    #[case::grant(
        Some(vec!["FaitPayOrder".to_string()]),
        json!({"Spot": ["SpotTrade"], "Wallet": ["AccountTransfer"], "FiatBitPay": ["FaitPayOrder"]}),
    )]
    #[case::revoke(
        Some(vec![]),
        json!({"Spot": ["SpotTrade"], "Wallet": ["AccountTransfer"], "FiatBitPay": []}),
    )]
    #[case::omitted(
        None,
        json!({"Spot": ["SpotTrade"], "Wallet": ["AccountTransfer"]}),
    )]
    fn test_update_sub_api_serializes_fiat_bit_pay(
        #[case] fiat_bit_pay: Option<Vec<String>>,
        #[case] expected_permissions: serde_json::Value,
    ) {
        let permissions = BybitApiKeyPermissionUpdate {
            spot: Some(vec!["SpotTrade".to_string()]),
            wallet: Some(vec!["AccountTransfer".to_string()]),
            fiat_bit_pay,
            ..Default::default()
        };

        let params = BybitUpdateSubApiParamsBuilder::default()
            .read_only(true)
            .permissions(permissions)
            .build()
            .unwrap();

        assert_eq!(
            serde_json::to_value(params).unwrap(),
            json!({"readOnly": 1, "permissions": expected_permissions}),
        );
    }

    #[rstest]
    #[case::omitted(None)]
    #[case::revoke(Some(vec![]))]
    #[case::grant(Some(vec!["ComplianceAppeal"]))]
    #[case::unknown(Some(vec!["ComplianceAppeal", "FutureCompliancePermission"]))]
    fn test_roundtrip_master_api_key_permission_update(#[case] compliance: Option<Vec<&str>>) {
        let mut body = json!({
            "readOnly": 0,
            "permissions": {
                "Spot": ["SpotTrade"],
                "Wallet": ["AccountTransfer", "SubMemberTransfer"],
                "Exchange": ["ExchangeHistory"],
            },
        });

        if let Some(values) = compliance {
            body["permissions"]["Compliance"] = json!(values);
        }

        let params: BybitUpdateMasterApiParams = serde_json::from_value(body.clone()).unwrap();

        assert_eq!(serde_json::to_value(params).unwrap(), body);
    }

    #[rstest]
    #[case::bybit_escaped("1001%3A1%2C1001%3A1", "cursor=1001%3A1%2C1001%3A1")]
    #[case::plain("page-2", "cursor=page-2")]
    fn test_transaction_log_params_send_cursor_as_returned(
        #[case] cursor: &str,
        #[case] expected: &str,
    ) {
        let params = BybitTransactionLogParamsBuilder::default()
            .cursor(cursor.to_string())
            .build()
            .unwrap();

        assert_eq!(serde_urlencoded::to_string(&params).unwrap(), expected);
    }

    #[rstest]
    #[case::lowercase_escapes("1001%3a1%2c1001%3a1")]
    #[case::escaped_space("p%20q")]
    #[case::invalid_utf8("%FF")]
    #[case::raw_delimiter("a&limit=50")]
    fn test_transaction_log_params_reject_a_cursor_the_query_would_alter(#[case] cursor: &str) {
        let params = BybitTransactionLogParamsBuilder::default()
            .cursor(cursor.to_string())
            .build()
            .unwrap();

        assert!(serde_urlencoded::to_string(&params).is_err());
    }

    #[rstest]
    fn test_amend_entry_builds_with_only_order_id() {
        let entry = BybitBatchAmendOrderEntryBuilder::default()
            .symbol("ETHUSDT".to_string())
            .order_id("12345".to_string())
            .price(Some("1600.0".to_string()))
            .build()
            .expect("amend entry should build with only order_id");

        assert_eq!(entry.order_id.as_deref(), Some("12345"));
        assert_eq!(entry.order_link_id, None);
    }

    #[rstest]
    fn test_amend_entry_builds_with_only_order_link_id() {
        let entry = BybitBatchAmendOrderEntryBuilder::default()
            .symbol("ETHUSDT".to_string())
            .order_link_id("link-1".to_string())
            .qty(Some("0.02".to_string()))
            .build()
            .expect("amend entry should build with only order_link_id");

        assert_eq!(entry.order_link_id.as_deref(), Some("link-1"));
        assert_eq!(entry.order_id, None);
    }

    #[rstest]
    fn test_amend_entry_builds_with_no_identifiers() {
        let entry = BybitBatchAmendOrderEntryBuilder::default()
            .symbol("ETHUSDT".to_string())
            .price(Some("1600.0".to_string()))
            .build()
            .expect("amend entry optional identifiers default to None");

        assert_eq!(entry.order_id, None);
        assert_eq!(entry.order_link_id, None);
    }

    #[rstest]
    fn test_cancel_entry_builds_with_only_order_id() {
        let entry = BybitBatchCancelOrderEntryBuilder::default()
            .symbol("ETHUSDT".to_string())
            .order_id("12345".to_string())
            .build()
            .expect("cancel entry should build with only order_id");

        assert_eq!(entry.order_id.as_deref(), Some("12345"));
        assert_eq!(entry.order_link_id, None);
    }

    #[rstest]
    fn test_cancel_entry_builds_with_only_order_link_id() {
        let entry = BybitBatchCancelOrderEntryBuilder::default()
            .symbol("ETHUSDT".to_string())
            .order_link_id("link-1".to_string())
            .build()
            .expect("cancel entry should build with only order_link_id");

        assert_eq!(entry.order_link_id.as_deref(), Some("link-1"));
        assert_eq!(entry.order_id, None);
    }
}
