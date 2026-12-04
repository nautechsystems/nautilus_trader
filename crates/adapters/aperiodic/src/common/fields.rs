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

//! Storage types and replay availability for aggregate fields.

use super::data_types::AperiodicDataset;

pub(crate) const SLIPPAGE_MEAN: &str = "slippage_mean";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FieldKind {
    Float32,
    Float64,
    Decimal32,
    Decimal64,
    Int32,
    Int64,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Field {
    pub name: &'static str,
    pub kind: FieldKind,
    pub archive_only: bool,
}

impl AperiodicDataset {
    pub(crate) const fn fields(self) -> &'static [Field] {
        use FieldKind::{Decimal32, Decimal64, Float32, Float64, Int32, Int64};

        const fn field(name: &'static str, kind: FieldKind) -> Field {
            Field {
                name,
                kind,
                archive_only: false,
            }
        }

        const fn archive(name: &'static str, kind: FieldKind) -> Field {
            Field {
                name,
                kind,
                archive_only: true,
            }
        }

        match self {
            Self::Ohlcv => {
                const {
                    &[
                        field("open", Decimal64),
                        field("high", Decimal64),
                        field("low", Decimal64),
                        field("close", Decimal64),
                        field("volume", Decimal32),
                        field("volume_notional", Decimal32),
                    ]
                }
            }
            Self::Flow => {
                const {
                    &[
                        field("taker_buy_volume", Decimal32),
                        field("taker_sell_volume", Decimal32),
                        field("taker_buy_count", Int32),
                        field("taker_sell_count", Int32),
                        field("volume_delta", Decimal32),
                        field("volume_delta_notional", Decimal32),
                        field("flow_entropy", Float32),
                        field("flow_toxicity_score", Float32),
                        field("taker_buy_sell_ratio", Float32),
                        field("taker_buy_sell_count_ratio", Float32),
                        field("taker_buy_sell_percentage", Float32),
                        field("taker_buy_sell_count_percentage", Float32),
                        field("taker_buy_small_order_volume", Decimal32),
                        field("taker_buy_small_order_count", Int32),
                        field("taker_buy_medium_order_volume", Decimal32),
                        field("taker_buy_medium_order_count", Int32),
                        field("taker_buy_large_order_volume", Decimal32),
                        field("taker_buy_large_order_count", Int32),
                        field("taker_sell_small_order_volume", Decimal32),
                        field("taker_sell_small_order_count", Int32),
                        field("taker_sell_medium_order_volume", Decimal32),
                        field("taker_sell_medium_order_count", Int32),
                        field("taker_sell_large_order_volume", Decimal32),
                        field("taker_sell_large_order_count", Int32),
                        field("taker_buy_small_order_percentage", Float32),
                        field("taker_buy_medium_order_percentage", Float32),
                        field("taker_buy_large_order_percentage", Float32),
                        field("taker_sell_small_order_percentage", Float32),
                        field("taker_sell_medium_order_percentage", Float32),
                        field("taker_sell_large_order_percentage", Float32),
                        field("taker_buy_small_order_count_percentage", Float32),
                        field("taker_buy_medium_order_count_percentage", Float32),
                        field("taker_buy_large_order_count_percentage", Float32),
                        field("taker_sell_small_order_count_percentage", Float32),
                        field("taker_sell_medium_order_count_percentage", Float32),
                        field("taker_sell_large_order_count_percentage", Float32),
                    ]
                }
            }
            Self::TradeSize => {
                const {
                    &[
                        field("small_order_volume", Decimal32),
                        field("small_order_count", Int32),
                        field("medium_order_volume", Decimal32),
                        field("medium_order_count", Int32),
                        field("large_order_volume", Decimal32),
                        field("large_order_count", Int32),
                        field("volume", Decimal32),
                        field("n_trades", Int32),
                        field("small_order_percentage", Float32),
                        field("medium_order_percentage", Float32),
                        field("large_order_percentage", Float32),
                        field("small_order_count_percentage", Float32),
                        field("medium_order_count_percentage", Float32),
                        field("large_order_count_percentage", Float32),
                        field("trade_amount_mean", Decimal32),
                        field("trade_amount_median", Decimal32),
                        field("trade_amount_std", Decimal32),
                        field("trade_amount_variance", Float32),
                        field("trade_amount_skewness", Float32),
                        field("trade_amount_kurtosis", Float32),
                        field("trade_amount_min", Decimal32),
                        field("trade_amount_max", Decimal32),
                        field("trade_amount_range_ratio", Float32),
                        field("trade_amount_cv", Float32),
                    ]
                }
            }
            Self::Range => {
                const {
                    &[
                        field("range", Decimal32),
                        field("range_bps", Float32),
                        field("price_mean", Decimal64),
                        field("price_median", Decimal64),
                        field("price_std", Decimal32),
                        field("price_variance", Float32),
                        field("price_skewness", Float32),
                        field("price_kurtosis", Float32),
                        field("price_range_ratio", Float32),
                        field("price_cv", Float32),
                    ]
                }
            }
            Self::Impact => {
                const {
                    &[
                        field("amihud_like", Float32),
                        field("kyle_like_lambda", Float32),
                        field("impact_per_notional", Float32),
                        archive("large_trade_reversal", Float32),
                        field("directional_impact_asymmetry", Float32),
                    ]
                }
            }
            Self::Updownticks => {
                const {
                    &[
                        field("uptick_count", Int32),
                        field("downtick_count", Int32),
                        field("unchanged_count", Int32),
                        field("uptick_volume", Decimal32),
                        field("downtick_volume", Decimal32),
                        field("unchanged_volume", Decimal32),
                        field("uptick_downtick_volume_ratio", Float32),
                        field("uptick_downtick_count_ratio", Float32),
                        field("uptick_count_percentage", Float32),
                        field("downtick_count_percentage", Float32),
                        field("unchanged_count_percentage", Float32),
                        field("unchanged_volume_percentage", Float32),
                        field("downtick_volume_percentage", Float32),
                        field("uptick_volume_percentage", Float32),
                    ]
                }
            }
            Self::RunStructure => {
                const {
                    &[
                        field("buy_run_max_len", Float32),
                        field("sell_run_max_len", Float32),
                        field("buy_run_mean_len", Float32),
                        field("sell_run_mean_len", Float32),
                        field("run_imbalance", Float32),
                        field("flip_rate", Float32),
                        field("price_change_on_flip", Decimal32),
                    ]
                }
            }
            Self::Returns => {
                const {
                    &[
                        field("logret_var", Float32),
                        field("realized_vol", Float32),
                        field("bipower_variation", Float32),
                        field("jump_ratio", Float32),
                        field("ret_autocorr_lag1", Float32),
                        field("trendiness", Float32),
                    ]
                }
            }
            Self::Slippage => {
                const {
                    &[
                        field(SLIPPAGE_MEAN, Decimal32),
                        field("slippage_bps_mean", Float32),
                        field("slippage_bps_std", Float32),
                        field("slippage_bps_median", Float32),
                        field("slippage_bps_p95", Float32),
                        field("slippage_bps_vwap", Float32),
                        field("slippage_bps_buy_mean", Float32),
                        field("slippage_bps_sell_mean", Float32),
                        field("slippage_bps_buy_sell_ratio", Float32),
                        field("slippage_bps_sell_buy_ratio", Float32),
                    ]
                }
            }
            Self::Basis => {
                const {
                    &[
                        field("basis", Decimal32),
                        field("basis_bps", Float32),
                        field("mark_price_spread", Decimal32),
                        field("mark_price_spread_bps", Float32),
                        field("basis_mean", Decimal32),
                        field("basis_bps_std", Float32),
                        field("mark_price_spread_mean", Decimal32),
                        field("mark_price_spread_bps_std", Float32),
                    ]
                }
            }
            Self::Funding => {
                const {
                    &[
                        field("funding_rate", Float32),
                        field("funding_rate_update_frequency", Float32),
                        field("funding_rate_avg_update_interval", Float32),
                    ]
                }
            }
            Self::OpenInterest => {
                const {
                    &[
                        field("open_interest", Decimal64),
                        field("open_interest_notional", Decimal64),
                        field("open_interest_pct_change", Float64),
                        field("open_interest_volatility", Float32),
                        field("oi_price_change_ratio", Float64),
                    ]
                }
            }
            Self::DerivativePrice => {
                const {
                    &[
                        field("last_price", Decimal64),
                        field("index_price", Decimal64),
                        field("mark_price", Decimal64),
                        field("last_price_pct_change", Float64),
                        field("index_price_pct_change", Float64),
                        field("mark_price_pct_change", Float64),
                        field("mark_index_pct_change_ratio", Float64),
                        field("mark_last_pct_change_ratio", Float64),
                        field("index_last_pct_change_ratio", Float64),
                    ]
                }
            }
            Self::Vtwap => const { &[field("vwap", Decimal64), field("twap", Decimal64)] },
            Self::L1Price => {
                const {
                    &[
                        field("ask_price", Decimal64),
                        field("bid_price", Decimal64),
                        field("ask_amount", Decimal64),
                        field("bid_amount", Decimal64),
                        field("quote_update_frequency", Int32),
                        field("avg_update_interval", Int64),
                        field("midprice", Decimal64),
                        field("weighted_midprice", Decimal64),
                        field("bid_price_twap", Decimal64),
                        field("ask_price_twap", Decimal64),
                        field("bid_price_vwap", Decimal64),
                        field("ask_price_vwap", Decimal64),
                    ]
                }
            }
            Self::L1Imbalance => {
                const {
                    &[
                        field("imbalance", Float32),
                        field("imbalance_avg", Float32),
                        field("imbalance_ratio", Float32),
                        field("imbalance_ratio_avg", Float32),
                        field("bid_percentage", Float32),
                        field("bid_percentage_avg", Float32),
                        field("ask_percentage", Float32),
                        field("ask_percentage_avg", Float32),
                        field("bid_ask_ratio", Float32),
                        field("bid_ask_ratio_avg", Float32),
                    ]
                }
            }
            Self::L1Liquidity => {
                const {
                    &[
                        field("spread", Decimal32),
                        field("spread_bps", Float32),
                        field("spread_depth_ratio", Float32),
                        field("total_depth", Decimal32),
                        field("dollar_depth_bid", Decimal32),
                        field("dollar_depth_ask", Decimal32),
                        field("total_dollar_depth", Decimal32),
                        field("spread_avg", Decimal32),
                        field("spread_bps_avg", Float32),
                        field("spread_depth_ratio_avg", Float32),
                        field("total_depth_avg", Decimal32),
                        field("dollar_depth_bid_avg", Decimal32),
                        field("dollar_depth_ask_avg", Decimal32),
                        field("total_dollar_depth_avg", Decimal32),
                    ]
                }
            }
            Self::L2Imbalance => {
                const {
                    &[
                        field("imbalance_5", Float32),
                        field("imbalance_ratio_5", Float32),
                        field("bid_ask_ratio_5", Float32),
                        field("imbalance_5_avg", Float32),
                        field("imbalance_ratio_5_avg", Float32),
                        field("bid_ask_ratio_5_avg", Float32),
                        field("imbalance_10", Float32),
                        field("imbalance_ratio_10", Float32),
                        field("bid_ask_ratio_10", Float32),
                        field("imbalance_10_avg", Float32),
                        field("imbalance_ratio_10_avg", Float32),
                        field("bid_ask_ratio_10_avg", Float32),
                        field("imbalance_20", Float32),
                        field("imbalance_ratio_20", Float32),
                        field("bid_ask_ratio_20", Float32),
                        field("imbalance_20_avg", Float32),
                        field("imbalance_ratio_20_avg", Float32),
                        field("bid_ask_ratio_20_avg", Float32),
                        field("imbalance_25", Float32),
                        field("imbalance_ratio_25", Float32),
                        field("bid_ask_ratio_25", Float32),
                        field("imbalance_25_avg", Float32),
                        field("imbalance_ratio_25_avg", Float32),
                        field("bid_ask_ratio_25_avg", Float32),
                    ]
                }
            }
            Self::L2Liquidity => {
                const {
                    &[
                        field("ask_agg_5", Decimal64),
                        field("bid_agg_5", Decimal64),
                        field("ask_agg_5_avg", Decimal32),
                        field("bid_agg_5_avg", Decimal32),
                        field("ask_agg_10", Decimal64),
                        field("bid_agg_10", Decimal64),
                        field("ask_agg_10_avg", Decimal32),
                        field("bid_agg_10_avg", Decimal32),
                        field("ask_agg_20", Decimal64),
                        field("bid_agg_20", Decimal64),
                        field("ask_agg_20_avg", Decimal32),
                        field("bid_agg_20_avg", Decimal32),
                        field("ask_agg_25", Decimal64),
                        field("bid_agg_25", Decimal64),
                        field("ask_agg_25_avg", Decimal32),
                        field("bid_agg_25_avg", Decimal32),
                    ]
                }
            }
            Self::FlowIndices => {
                const {
                    &[
                        field("conviction", Float64),
                        field("flow_pressure", Float64),
                    ]
                }
            }
            Self::Positioning => {
                const {
                    &[
                        field("open_interest_divergence", Float64),
                        field("leverage_index", Float64),
                        field("crowding", Float64),
                    ]
                }
            }
        }
    }
}
