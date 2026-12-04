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
Discover and load up to ten rows from an Aperiodic aggregate series.

Set `APERIODIC_API_KEY` to a key with history access. Pass the dataset and two inclusive
interval-close timestamps with UTC offsets.

"""

import argparse
import asyncio
from datetime import datetime

from nautilus_trader.adapters.aperiodic import AperiodicDataClientConfig
from nautilus_trader.adapters.aperiodic import AperiodicDataLoader
from nautilus_trader.adapters.aperiodic import AperiodicDataset
from nautilus_trader.adapters.aperiodic import AperiodicSeries
from nautilus_trader.core.datetime import dt_to_unix_nanos


ROW_LIMIT = 10


async def main(args: argparse.Namespace) -> None:
    """
    Request one dataset and print the returned payloads.
    """
    series = AperiodicSeries(args.dataset, args.exchange, args.symbol, args.interval, args.clock)
    loader = AperiodicDataLoader(AperiodicDataClientConfig())
    catalog = await loader.catalog()
    symbols = await loader.symbols(args.exchange)
    print(f"Catalog datasets: {len(catalog['metrics'])}")
    print(f"Symbols on {args.exchange}: {len(symbols['symbols'])}")
    rows = await loader.request_series(series, args.start, args.end, ROW_LIMIT)
    print(f"Received {len(rows)} rows for {args.exchange}/{args.symbol}")

    for row in rows:
        print(bytes(row.to_json_bytes()).decode())


def parse_close(value: str) -> int:
    """
    Convert an offset-aware close timestamp to Unix nanoseconds.
    """
    msg = "expected a timestamp with a UTC offset at or after the Unix epoch"
    try:
        timestamp = datetime.strptime(value, "%Y-%m-%dT%H:%M:%S%z")
        nanos = dt_to_unix_nanos(timestamp)
    except (ValueError, OverflowError) as e:
        raise argparse.ArgumentTypeError(msg) from e

    if nanos < 0:
        raise argparse.ArgumentTypeError(msg)
    return nanos


def parse_dataset(value: str) -> AperiodicDataset:
    """
    Resolve the provider dataset name to a dataset selector.
    """
    dataset = getattr(AperiodicDataset, value.upper(), None)
    if not isinstance(dataset, AperiodicDataset):
        raise argparse.ArgumentTypeError(f"unsupported dataset: {value}")
    return dataset


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("dataset", type=parse_dataset)
    parser.add_argument("start", metavar="START_RFC3339", type=parse_close)
    parser.add_argument("end", metavar="END_RFC3339", type=parse_close)
    parser.add_argument("--exchange", default="binance-futures")
    parser.add_argument("--symbol", default="perpetual-BTC-USDT:USDT")
    parser.add_argument("--interval", default="1m")
    parser.add_argument("--clock", choices=("true", "exchange"), default="true")
    asyncio.run(main(parser.parse_args()))
