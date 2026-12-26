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
Request recent NVDA news and stream new items for two minutes.

Set `GRIDNEWS_API_KEY` to a key with Query and Stream API access.

"""

import asyncio
from datetime import UTC
from datetime import datetime
from datetime import timedelta

from nautilus_trader.adapters.gridnews import GridNewsDataClientConfig
from nautilus_trader.adapters.gridnews import GridNewsDataClientFactory
from nautilus_trader.adapters.gridnews import GridNewsEvent
from nautilus_trader.common import DataActor
from nautilus_trader.common import DataResponse
from nautilus_trader.common import Environment
from nautilus_trader.live import LiveNode
from nautilus_trader.model import ClientId
from nautilus_trader.model import CustomData
from nautilus_trader.model import DataType
from nautilus_trader.model import TraderId


NODE_NAME = "GRIDNEWS-DATA-TESTER"
TRADER_ID = TraderId("TESTER-001")
CLIENT_ID = ClientId("GRIDNEWS")
DATA_TYPE = DataType(GridNewsEvent.__name__)
SYMBOL = "NVDA"
SEARCH_WINDOW = timedelta(hours=24)
SEARCH_LIMIT = 10
RUN_SECONDS = 120


class GridNewsDataTester(DataActor):
    """
    Log historical and live GridNews headlines.
    """

    def on_start(self) -> None:
        """
        Request recent news and subscribe to new items.
        """
        end = datetime.now(UTC)
        self.request_data(
            DATA_TYPE,
            client_id=CLIENT_ID,
            start=end - SEARCH_WINDOW,
            end=end,
            limit=SEARCH_LIMIT,
            params={"symbols": SYMBOL, "skip_catalog_data": True},
        )
        self.subscribe_data(DATA_TYPE, client_id=CLIENT_ID, params={"symbol": SYMBOL})

    def on_stop(self) -> None:
        """
        Clear the live news subscription.
        """
        self.unsubscribe_data(DATA_TYPE, client_id=CLIENT_ID)

    def on_data_response(self, response: DataResponse) -> None:
        """
        Log a failed historical request.
        """
        if response.failure_reason is not None:
            self.log.error(response.failure_reason)

    def on_historical_data(self, data: list[CustomData]) -> None:
        """
        Log headlines returned by the historical request.
        """
        for item in data:
            message = f"Historical: {item.data.title}"
            self.log.info(message)

    def on_data(self, data: CustomData) -> None:
        """
        Log the headline of a streamed item.
        """
        message = f"Live: {data.data.title}"
        self.log.info(message)


async def main() -> None:
    """
    Run the live node for two minutes.
    """
    node = (
        LiveNode.builder(NODE_NAME, TRADER_ID, Environment.LIVE)
        .with_load_state(False)
        .with_save_state(False)
        .with_reconciliation(False)
        .with_timeout_portfolio_secs(0)
        .with_delay_post_stop_secs(12)
        .add_data_client(str(CLIENT_ID), GridNewsDataClientFactory(), GridNewsDataClientConfig())
        .build()
    )
    node.add_actor(GridNewsDataTester())
    handle = node.handle()
    task = asyncio.create_task(node.run_async())
    try:
        await asyncio.wait_for(asyncio.shield(task), timeout=RUN_SECONDS)
    except TimeoutError:
        pass
    finally:
        handle.stop()
        await task


if __name__ == "__main__":
    asyncio.run(main())
