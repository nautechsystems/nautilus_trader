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

#![no_main]

//! Fuzz Lighter execution, position, fill, and account-state report parsers.

use nautilus_lighter::{
    http::models::{
        LighterAccountsResponse, LighterBinaryOptionPosition, LighterBinaryOptionPositions,
        LighterOrder, LighterOrders, LighterTrade, LighterTrades,
    },
    websocket::{
        messages::{LighterAsset, LighterPosition, LighterUserStats, LighterWsFrame, LighterWsTx},
        parse::build_unified_account_state,
    },
};
use nautilus_live::fuzz::fuzz_target;
use nautilus_model::types::{AccountBalance, MarginBalance};

#[path = "../common/mod.rs"]
mod common;

fn check_account_state(balances: Vec<AccountBalance>, margin: Option<MarginBalance>) {
    if balances.is_empty() && margin.is_none() {
        return;
    }

    let account_id = common::account_id();
    let state = build_unified_account_state(
        balances,
        margin,
        account_id,
        common::TS_INIT,
        common::TS_INIT,
    );
    assert_eq!(state.account_id, account_id);
    assert!(state.is_reported);
}

fn check_account_frame(frame: &LighterWsFrame) {
    match frame {
        LighterWsFrame::AccountOrders { orders, .. }
        | LighterWsFrame::AccountAllOrdersSnapshot { orders, .. }
        | LighterWsFrame::AccountAllOrders { orders, .. } => {
            orders
                .values()
                .flatten()
                .for_each(common::check_order_report);
        }
        LighterWsFrame::AccountAllTradesSnapshot { trades, .. } => {
            trades.iter().for_each(common::check_fill_report);
        }
        LighterWsFrame::AccountAllTrades { trades, .. } => {
            trades
                .values()
                .flatten()
                .for_each(common::check_fill_report);
        }
        LighterWsFrame::AccountAllPositionsSnapshot {
            positions,
            bo_positions,
            ..
        }
        | LighterWsFrame::AccountAllPositions {
            positions,
            bo_positions,
            ..
        } => {
            positions.values().for_each(common::check_position_report);

            if let Some(LighterBinaryOptionPositions::Positions(map)) = bo_positions {
                map.values()
                    .for_each(common::check_binary_option_position_report);
            }
        }
        LighterWsFrame::AccountAllAssets { assets, .. } => {
            let balances: Vec<_> = assets
                .values()
                .filter_map(common::check_asset_balance)
                .collect();
            check_account_state(balances, None);
        }
        LighterWsFrame::UserStats { stats, .. } => {
            let margin = common::check_user_stats_margin(stats);
            check_account_state(Vec::new(), margin);
        }
        _ => {}
    }
}

fuzz_target!(|data: &[u8]| {
    let Some(data) = common::capped(data) else {
        return;
    };

    if let Ok(frame) = serde_json::from_slice::<LighterWsFrame>(data) {
        check_account_frame(&frame);
    }

    if let Ok(accounts) = serde_json::from_slice::<LighterAccountsResponse>(data) {
        for account in &accounts.accounts {
            if let Some(LighterBinaryOptionPositions::Positions(positions)) = &account.bo_positions
            {
                positions
                    .iter()
                    .for_each(common::check_binary_option_position_report);
            }
        }
    }

    if let Ok(order) = serde_json::from_slice::<LighterOrder>(data) {
        common::check_order_report(&order);
    }

    if let Ok(orders) = serde_json::from_slice::<LighterOrders>(data) {
        orders.orders.iter().for_each(common::check_order_report);
    }

    if let Ok(trade) = serde_json::from_slice::<LighterTrade>(data) {
        common::check_fill_report(&trade);
    }

    if let Ok(trades) = serde_json::from_slice::<LighterTrades>(data) {
        trades.trades.iter().for_each(common::check_fill_report);
    }

    if let Ok(pos) = serde_json::from_slice::<LighterBinaryOptionPosition>(data) {
        common::check_binary_option_position_report(&pos);
    }

    if let Ok(pos) = serde_json::from_slice::<LighterPosition>(data) {
        common::check_position_report(&pos);
    }

    let mut balances = Vec::new();
    if let Ok(asset) = serde_json::from_slice::<LighterAsset>(data)
        && let Some(balance) = common::check_asset_balance(&asset)
    {
        balances.push(balance);
    }

    let margin = serde_json::from_slice::<LighterUserStats>(data)
        .ok()
        .and_then(|stats| common::check_user_stats_margin(&stats));
    check_account_state(balances, margin);

    let _ = serde_json::from_slice::<LighterWsTx>(data);
});
