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
Stream Hyperliquid market data with the built-in DataTester actor.

Running this example connects to Hyperliquid mainnet and starts subscriptions for the
configured instrument immediately, logging all received data. No orders are placed.

"""

from __future__ import annotations

from nautilus_trader.adapters.hyperliquid import HyperliquidDataClientConfig
from nautilus_trader.adapters.hyperliquid import HyperliquidDataClientFactory
from nautilus_trader.adapters.hyperliquid import HyperliquidEnvironment
from nautilus_trader.common import Environment
from nautilus_trader.live import LiveNode
from nautilus_trader.model import ClientId
from nautilus_trader.model import InstrumentId
from nautilus_trader.model import TraderId
from nautilus_trader.testkit import DataTester
from nautilus_trader.testkit import DataTesterConfig


HYPERLIQUID = "HYPERLIQUID"
TRADER_ID = TraderId.from_str("TESTER-001")
INSTRUMENT_ID = InstrumentId.from_str(f"BTC-USD-PERP.{HYPERLIQUID}")


def main() -> None:
    """
    Run the example.
    """
    node = (
        LiveNode.builder("HYPERLIQUID-DATA-TESTER-001", TRADER_ID, Environment.LIVE)
        .add_data_client(
            None,
            HyperliquidDataClientFactory(),
            HyperliquidDataClientConfig(environment=HyperliquidEnvironment.MAINNET),
        )
        .build()
    )
    node.add_actor(
        DataTester(
            DataTesterConfig(
                client_id=ClientId.from_str(HYPERLIQUID),
                instrument_ids=[INSTRUMENT_ID],
                subscribe_quotes=True,
                subscribe_trades=True,
                subscribe_mark_prices=True,
                subscribe_index_prices=True,
                subscribe_funding_rates=True,
                manage_book=True,
                log_data=True,
            ),
        ),
    )

    node.run()


if __name__ == "__main__":
    main()
