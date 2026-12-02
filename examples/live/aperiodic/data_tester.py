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
Stream 1-minute arrival-clock aggregates from three venues for up to 150 seconds.

Set `APERIODIC_API_KEY` to a key with access to the live channels. The node also needs
access to Binance USD-M public instrument metadata.

"""

import asyncio
import time

from nautilus_trader.adapters.aperiodic import AperiodicDataClientConfig
from nautilus_trader.adapters.aperiodic import AperiodicDataClientFactory
from nautilus_trader.adapters.aperiodic import AperiodicDataset
from nautilus_trader.adapters.aperiodic import AperiodicSeries
from nautilus_trader.common import DataActor
from nautilus_trader.common import Environment
from nautilus_trader.live import LiveNode
from nautilus_trader.model import ClientId
from nautilus_trader.model import CustomData
from nautilus_trader.model import InstrumentId
from nautilus_trader.model import TraderId


NODE_NAME = "APERIODIC-DATA-TESTER"
TRADER_ID = TraderId("TESTER-001")
CLIENT_ID = ClientId("APERIODIC")
INSTRUMENT_ID = InstrumentId.from_str("BTCUSDT-PERP.BINANCE")
DATASETS = (AperiodicDataset.OHLCV, AperiodicDataset.FLOW)

DATA_TYPES = (
    *(dataset.data_type(INSTRUMENT_ID) for dataset in DATASETS),
    AperiodicSeries(
        AperiodicDataset.OHLCV,
        "okx-perps",
        "perpetual-BTC-USDT:USDT",
        "1m",
        "true",
    ).data_type(),
    AperiodicSeries(
        AperiodicDataset.VTWAP,
        "hyperliquid-perps",
        "perpetual-XYZ:TSLA-USDC:USDC",
        "1m",
        "true",
    ).data_type(),
)

MINUTE_MS = 60_000
RUN_SECONDS = 150


class AperiodicDataTester(DataActor):
    """
    Subscribes to the selected custom data topics and logs their payloads.
    """

    def on_start(self) -> None:
        """
        Replay five minutes and subscribe to the selected arrival-clock series.
        """
        now_ms = time.time_ns() // 1_000_000
        since = (now_ms // MINUTE_MS - 5) * MINUTE_MS

        for data_type in DATA_TYPES:
            self.subscribe_data(
                data_type,
                client_id=CLIENT_ID,
                params={"since": since, "snapshot": True},
            )

    def on_stop(self) -> None:
        """
        Unsubscribe from the selected series.
        """
        for data_type in DATA_TYPES:
            self.unsubscribe_data(data_type, client_id=CLIENT_ID)

    def on_data(self, data: CustomData) -> None:
        """
        Log the received payload.
        """
        self.log.info(bytes(data.to_json_bytes()).decode())


async def main() -> None:
    """
    Run the live node with a finite observation window.
    """
    node = (
        LiveNode.builder(NODE_NAME, TRADER_ID, Environment.LIVE)
        .with_load_state(False)
        .with_save_state(False)
        .with_reconciliation(False)
        .with_timeout_portfolio_secs(0)
        .with_delay_post_stop_secs(0)
        .add_data_client(str(CLIENT_ID), AperiodicDataClientFactory(), AperiodicDataClientConfig())
        .build()
    )
    node.add_actor(AperiodicDataTester())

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
