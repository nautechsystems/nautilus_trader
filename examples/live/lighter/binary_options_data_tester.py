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
Stream Lighter Core binary options market data with the built-in DataTester actor.

Running this script requests the open markets that match the constants below, connects
to the configured Lighter environment, and subscribes to book deltas, quotes, trades,
trading status, and final closes for those that expire first. No orders are placed and
no credentials are required.

The defaults select Verdict markets on Lighter Testnet. To stream the native ETH Up/Down
series, set LIGHTER_ENVIRONMENT to LighterEnvironment.MAINNET, CREATOR_ACCOUNT_INDEX to
None, and TAG to "eth-updown-5m". Restart the tester to select later windows.

"""

from __future__ import annotations

import json
import time
import urllib.parse
import urllib.request

from nautilus_trader.adapters.lighter import LIGHTER
from nautilus_trader.adapters.lighter import LighterBinaryOptionsConfig
from nautilus_trader.adapters.lighter import LighterDataClientConfig
from nautilus_trader.adapters.lighter import LighterDataClientFactory
from nautilus_trader.adapters.lighter import LighterEnvironment
from nautilus_trader.common import Environment
from nautilus_trader.core import NAUTILUS_USER_AGENT
from nautilus_trader.live import LiveNode
from nautilus_trader.model import ClientId
from nautilus_trader.model import InstrumentId
from nautilus_trader.model import TraderId
from nautilus_trader.testkit import DataTester
from nautilus_trader.testkit import DataTesterConfig


BASE_URL_MAINNET = "https://mainnet.zklighter.elliot.ai"
BASE_URL_TESTNET = "https://api.testnet.lighter.xyz"
LIGHTER_ENVIRONMENT = LighterEnvironment.TESTNET
CREATOR_ACCOUNT_INDEX = 11  # Verdict on Lighter Testnet
TAG = None
MAX_MARKETS = 3
TRADER_ID = TraderId.from_str("TESTER-001")


def main() -> None:
    """
    Run the example.
    """
    instrument_ids = request_open_instrument_ids(
        environment=LIGHTER_ENVIRONMENT,
        creator_account_index=CREATOR_ACCOUNT_INDEX,
        tag=TAG,
    )[:MAX_MARKETS]

    node = (
        LiveNode.builder("LIGHTER-BINARY-OPTIONS-DATA-TESTER-001", TRADER_ID, Environment.LIVE)
        .add_data_client(
            LIGHTER,
            LighterDataClientFactory(),
            LighterDataClientConfig(
                environment=LIGHTER_ENVIRONMENT,
                binary_options=LighterBinaryOptionsConfig(
                    creator_account_index=CREATOR_ACCOUNT_INDEX,
                    tag=TAG,
                ),
            ),
        )
        .build()
    )
    node.add_actor(
        DataTester(
            DataTesterConfig(
                client_id=ClientId.from_str(LIGHTER),
                instrument_ids=instrument_ids,
                subscribe_book_deltas=True,
                subscribe_quotes=True,
                subscribe_trades=True,
                subscribe_instrument_status=True,
                subscribe_instrument_close=True,
                request_trades=True,
                manage_book=True,
                log_data=True,
            ),
        ),
    )

    node.run()


def request_open_instrument_ids(
    *,
    environment: LighterEnvironment,
    creator_account_index: int | None,
    tag: str | None,
    min_secs_to_expiry: int = 0,
) -> list[InstrumentId]:
    """
    Request the IDs of the open binary option markets, ordered by expiration.

    Assumes complete order book metadata, which the native clients validate.

    """
    base_url = BASE_URL_TESTNET if environment == LighterEnvironment.TESTNET else BASE_URL_MAINNET
    filters = {"creator_account_index": creator_account_index, "tag": tag}
    params = {name: value for name, value in filters.items() if value is not None}
    params |= {"active": "true", "limit": 100}

    books = {}
    seen_cursors = set()

    while True:
        query = urllib.parse.urlencode(params)
        url = f"{base_url}/api/v1/events?{query}"
        request = urllib.request.Request(url, headers={"User-Agent": NAUTILUS_USER_AGENT})  # noqa: S310
        with urllib.request.urlopen(request, timeout=10) as response:  # noqa: S310
            page = json.load(response)

        if page["code"] != 200:
            raise RuntimeError(f"Lighter events request failed: {page}")

        books |= {
            book["market_id"]: book
            for event in page.get("events") or []
            for book in event.get("order_books") or []
        }

        cursor = page.get("next_cursor")
        if not cursor or cursor in seen_cursors:
            break
        seen_cursors.add(cursor)
        params["cursor"] = cursor

    now_ms = int(time.time() * 1_000)
    min_end_ms = now_ms + min_secs_to_expiry * 1_000
    open_books = [
        book
        for book in books.values()
        if book["start_timestamp"] <= now_ms
        and book["end_timestamp"] > min_end_ms
        and book["status"] == "active"
        and not book.get("is_frozen")
        and book.get("settlement_type") in (0, 1)  # Discrete or continuous
        and book["settlement_cap"] == 10 ** book["price_decimals"]  # 1 USDC full payout
    ]

    if not open_books:
        raise RuntimeError("No open binary option markets match the configured filters")

    return [
        InstrumentId.from_str(
            f"{book['symbol'].strip().upper()}-{book['market_id']}-BO.{LIGHTER}",
        )
        for book in sorted(open_books, key=lambda book: book["end_timestamp"])
    ]


if __name__ == "__main__":
    main()
