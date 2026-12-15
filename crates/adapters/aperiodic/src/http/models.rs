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

//! Binance USD-M exchange information response models.

use serde::Deserialize;
use serde_json::Value;

#[derive(Debug, Deserialize)]
pub(crate) struct BinanceExchangeInfo {
    pub symbols: Vec<Value>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct BinanceUsdSymbol {
    pub pair: String,
    pub contract_type: String,
    pub status: BinanceTradingStatus,
    pub underlying_type: String,
    pub base_asset: String,
    pub quote_asset: String,
    pub margin_asset: String,
    pub filters: Vec<BinanceSymbolFilter>,
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub(crate) enum BinanceTradingStatus {
    Trading,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Deserialize)]
#[serde(
    tag = "filterType",
    rename_all = "SCREAMING_SNAKE_CASE",
    rename_all_fields = "camelCase"
)]
pub(crate) enum BinanceSymbolFilter {
    PriceFilter {
        tick_size: String,
        min_price: String,
        max_price: String,
    },
    LotSize {
        step_size: String,
        min_qty: String,
        max_qty: String,
    },
    MinNotional {
        notional: String,
    },
    #[serde(other)]
    Other,
}
