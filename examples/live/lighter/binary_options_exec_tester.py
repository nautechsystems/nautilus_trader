#!/usr/bin/env python3
# -------------------------------------------------------------------------------------------------
#  Copyright (C) 2015-2026 Nautech Systems Pty Ltd. All rights reserved.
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
Test Lighter Core binary options execution with the built-in ExecTester strategy.

WARNING: Running this script connects to the configured Lighter environment and places REAL orders
immediately. It requests the open markets that match the constants below and trades the first to
expire that has more than MIN_SECS_TO_EXPIRY seconds left. On start it opens a position with an IOC
market order, then maintains post-only limit quotes on both sides of the book. On stop it cancels all
orders and tries to close all positions with IOC market orders that are not reduce-only, so check that
the account is flat afterwards. The default target is Lighter Testnet, where no real funds are at risk;
Lighter Mainnet uses real funds. Run only against an account you intend to test. The strategy has no
alpha advantage whatsoever and is not intended for production trading.

All prices are in YES terms: a buy opens YES exposure and a sell opens NO exposure.

The defaults select Verdict markets. To trade the native ETH Up/Down series with real funds, set
LIGHTER_ENVIRONMENT to LighterEnvironment.MAINNET, CREATOR_ACCOUNT_INDEX to None, and TAG to
"eth-updown-15m".
Credentials resolve from `LIGHTER_TESTNET_*` or `LIGHTER_*`, as selected by the environment.

"""

from __future__ import annotations

from decimal import Decimal

from binary_options_data_tester import request_open_instrument_ids

from nautilus_trader.adapters.lighter import LIGHTER
from nautilus_trader.adapters.lighter import LighterBinaryOptionsConfig
from nautilus_trader.adapters.lighter import LighterDataClientConfig
from nautilus_trader.adapters.lighter import LighterDataClientFactory
from nautilus_trader.adapters.lighter import LighterEnvironment
from nautilus_trader.adapters.lighter import LighterExecutionClientConfig
from nautilus_trader.adapters.lighter import LighterExecutionClientFactory
from nautilus_trader.common import Environment
from nautilus_trader.config import LiveExecutionEngineConfig
from nautilus_trader.live import LiveNode
from nautilus_trader.model import AccountId
from nautilus_trader.model import ClientId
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
LIGHTER_ENVIRONMENT = LighterEnvironment.TESTNET
CREATOR_ACCOUNT_INDEX = 11  # Verdict on Lighter Testnet
TAG = None
MIN_SECS_TO_EXPIRY = 300
TRADER_ID = TraderId.from_str("TESTER-001")
ACCOUNT_ID = AccountId.from_str(f"{LIGHTER}-001")
STRATEGY_ID = StrategyId.from_str("EXEC_TESTER-001")

ORDER_QTY = "5"  # Lighter Mainnet Up/Down minimum
OPEN_POSITION_ON_START_QTY = Decimal(ORDER_QTY)  # Negate to open NO exposure
TOB_OFFSET_TICKS = 5


def main() -> None:
    """
    Run the example.
    """
    instrument_id = request_open_instrument_ids(
        environment=LIGHTER_ENVIRONMENT,
        creator_account_index=CREATOR_ACCOUNT_INDEX,
        tag=TAG,
        min_secs_to_expiry=MIN_SECS_TO_EXPIRY,
    )[0]

    binary_options = LighterBinaryOptionsConfig(
        creator_account_index=CREATOR_ACCOUNT_INDEX,
        tag=TAG,
    )

    node = (
        LiveNode.builder("LIGHTER-BINARY-OPTIONS-EXEC-TESTER-001", TRADER_ID, Environment.LIVE)
        .with_reconciliation(reconciliation=True)
        .with_exec_engine_config(
            LiveExecutionEngineConfig(
                reconciliation_lookback_mins=60,
                reconciliation_instrument_ids=[str(instrument_id)],
            ),
        )
        .add_data_client(
            LIGHTER,
            LighterDataClientFactory(),
            LighterDataClientConfig(
                environment=LIGHTER_ENVIRONMENT,
                binary_options=binary_options,
            ),
        )
        .add_exec_client(
            LIGHTER,
            LighterExecutionClientFactory(),
            LighterExecutionClientConfig(
                account_id=ACCOUNT_ID,
                environment=LIGHTER_ENVIRONMENT,
                binary_options=binary_options,
            ),
        )
        .build()
    )
    node.add_strategy(
        ExecTester(
            ExecTesterConfig(
                strategy_id=STRATEGY_ID,
                instrument_id=instrument_id,
                client_id=ClientId.from_str(LIGHTER),
                external_order_instrument_ids=[instrument_id],
                order_qty=Quantity.from_str(ORDER_QTY),
                subscribe_quotes=True,
                subscribe_trades=False,
                open_position_on_start_qty=OPEN_POSITION_ON_START_QTY,
                open_position_on_first_quote=True,
                open_position_time_in_force=TimeInForce.IOC,
                enable_limit_buys=True,
                enable_limit_sells=True,
                tob_offset_ticks=TOB_OFFSET_TICKS,
                clamp_to_instrument_price_range=True,
                use_post_only=True,
                cancel_orders_on_stop=True,
                close_positions_on_stop=True,
                close_positions_time_in_force=TimeInForce.IOC,
                reduce_only_on_stop=False,  # Lighter binary options reject reduce-only orders
                dry_run=DRY_RUN,
                log_data=False,
            ),
        ),
    )

    node.run()


if __name__ == "__main__":
    main()
