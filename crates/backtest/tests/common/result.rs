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

use serde_json::{Value, json};

pub(crate) fn test_document() -> Value {
    json!({
        "accounts": [],
        "components": {
            "actor_ids": [],
            "exec_algorithm_ids": [],
            "strategy_ids": [],
            "trader_state": "STOPPED",
        },
        "diagnostics": [],
        "fills": [],
        "orders": [],
        "portfolio_snapshots": [],
        "position_snapshots": [],
        "positions": [],
        "run": {
            "backtest_end_ns": "2",
            "backtest_start_ns": "1",
            "iterations": "1",
            "outcome": "completed",
            "run_config_id": null,
            "total_events": "0",
            "total_orders": "0",
            "total_positions": "0",
            "trader_id": "TRADER-001",
        },
        "schema": "nautilus-backtest-result/v1",
        "statistics": {
            "general": {},
            "pnls": {},
            "returns": {},
            "returns_series": [],
        },
        "summary": {},
    })
}
