#!/usr/bin/env python3
# -------------------------------------------------------------------------------------------------
#  Copyright (C) 2015-2027 Nautech Systems Pty Ltd. All rights reserved.
#  https://nautechsystems.io
#
#  Licensed under the GNU Lesser General Public License Version 3.0 (the "License");
#  You may not use this file except in compliance with the License.
#  You may obtain a copy of the License at https://www.gnu.org/licenses/lgpl-3.0.en.html
#
#  Unless required by applicable law or agreed to in writing, software
#  distributed under the License is distributed on an "AS IS" BASIS,
#  WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
#  See the License for the specific language governing permissions and
#  limitations under the License.
# -------------------------------------------------------------------------------------------------
"""
Test Hyperliquid execution with the built-in ExecTester strategy.

WARNING: This example connects to Hyperliquid mainnet and places REAL orders with
REAL funds. On start it opens a position with an IOC order, then maintains
post-only limit quotes on both sides of the book. On stop it cancels all orders
and closes all positions. Run only against a funded account you intend to test.
The strategy has no alpha advantage whatsoever and is not intended for production
trading.

"""

from __future__ import annotations

from decimal import Decimal

from nautilus_trader.adapters.hyperliquid import HyperliquidDataClientConfig
from nautilus_trader.adapters.hyperliquid import HyperliquidDataClientFactory
from nautilus_trader.adapters.hyperliquid import HyperliquidEnvironment
from nautilus_trader.adapters.hyperliquid import HyperliquidExecutionClientConfig
from nautilus_trader.adapters.hyperliquid import HyperliquidExecutionClientFactory
from nautilus_trader.common import Environment
from nautilus_trader.config import LiveExecutionEngineConfig
from nautilus_trader.config import LiveRiskEngineConfig
from nautilus_trader.live import LiveNode
from nautilus_trader.model import AccountId
from nautilus_trader.model import ClientId
from nautilus_trader.model import InstrumentId
from nautilus_trader.model import Quantity
from nautilus_trader.model import StrategyId
from nautilus_trader.model import TimeInForce
from nautilus_trader.model import TraderId
from nautilus_trader.testkit import ExecTester
from nautilus_trader.testkit import ExecTesterConfig


# WARNING: With DRY_RUN = False, this tester submits orders to the configured
# environment and may use real funds. Set DRY_RUN = True to connect without
# submitting orders or sending shutdown cancel/close commands.
DRY_RUN = False
HYPERLIQUID = "HYPERLIQUID"
TRADER_ID = TraderId.from_str("TESTER-001")
ACCOUNT_ID = AccountId.from_str("HYPERLIQUID-001")
STRATEGY_ID = StrategyId.from_str("EXEC_TESTER-001")
INSTRUMENT_ID = InstrumentId.from_str(f"ETH-USD-PERP.{HYPERLIQUID}")
ORDER_QTY = "0.01"
TOB_OFFSET_TICKS = 500


def main() -> None:
    """
    Run the example.
    """
    node = (
        LiveNode.builder("HYPERLIQUID-EXEC-TESTER-001", TRADER_ID, Environment.LIVE)
        .with_reconciliation(reconciliation=True)
        .with_exec_engine_config(
            LiveExecutionEngineConfig(reconciliation_lookback_mins=24 * 60),
        )
        .with_risk_engine_config(LiveRiskEngineConfig(bypass=True))
        .add_data_client(
            None,
            HyperliquidDataClientFactory(),
            HyperliquidDataClientConfig(environment=HyperliquidEnvironment.MAINNET),
        )
        .add_exec_client(
            None,
            HyperliquidExecutionClientFactory(),
            HyperliquidExecutionClientConfig(
                account_id=ACCOUNT_ID,
                environment=HyperliquidEnvironment.MAINNET,
            ),
        )
        .build()
    )
    node.add_strategy(
        ExecTester(
            ExecTesterConfig(
                strategy_id=STRATEGY_ID,
                instrument_id=INSTRUMENT_ID,
                client_id=ClientId.from_str(HYPERLIQUID),
                external_order_instrument_ids=[INSTRUMENT_ID],
                order_qty=Quantity.from_str(ORDER_QTY),
                subscribe_quotes=True,
                subscribe_trades=True,
                open_position_on_start_qty=Decimal(ORDER_QTY),
                open_position_on_first_quote=True,
                open_position_time_in_force=TimeInForce.IOC,
                enable_limit_buys=True,
                enable_limit_sells=True,
                tob_offset_ticks=TOB_OFFSET_TICKS,
                use_post_only=True,
                cancel_orders_on_stop=True,
                close_positions_on_stop=True,
                reduce_only_on_stop=False,
                dry_run=DRY_RUN,
                log_data=False,
            ),
        ),
    )

    node.run()


if __name__ == "__main__":
    main()
