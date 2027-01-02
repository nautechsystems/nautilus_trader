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
Detect bursts of NVDA news and measure how the price moves around them.

Run `download`, `backtest`, and `live` in that order. The backtest replays two weeks of
GridNews headlines against one-minute Lighter bars. The live run uses the same detector on
streamed news. No orders are placed.

"""

import argparse
import os
from collections.abc import Iterable
from collections.abc import Sequence
from dataclasses import dataclass
from dataclasses import field
from datetime import timedelta
from decimal import Decimal
from getpass import getpass
from pathlib import Path
from statistics import median

from nautilus_trader.adapters.gridnews import GridNewsDataClientConfig
from nautilus_trader.adapters.gridnews import GridNewsDataClientFactory
from nautilus_trader.adapters.gridnews import GridNewsEvent
from nautilus_trader.adapters.lighter import LIGHTER
from nautilus_trader.adapters.lighter import LighterDataClientConfig
from nautilus_trader.adapters.lighter import LighterDataClientFactory
from nautilus_trader.adapters.lighter import LighterEnvironment
from nautilus_trader.backtest import BacktestEngine
from nautilus_trader.common import DataActor
from nautilus_trader.common import DataResponse
from nautilus_trader.common import Environment
from nautilus_trader.common import LogLevel
from nautilus_trader.config import BacktestEngineConfig
from nautilus_trader.config import DataActorConfig
from nautilus_trader.config import LoggerConfig
from nautilus_trader.core import unix_nanos_to_dt
from nautilus_trader.execution import MakerTakerFeeModel
from nautilus_trader.live import LiveNode
from nautilus_trader.model import AccountType
from nautilus_trader.model import Bar
from nautilus_trader.model import BarType
from nautilus_trader.model import ClientId
from nautilus_trader.model import CryptoPerpetual
from nautilus_trader.model import CustomData
from nautilus_trader.model import DataType
from nautilus_trader.model import Money
from nautilus_trader.model import NautilusDataType
from nautilus_trader.model import OmsType
from nautilus_trader.model import TraderId
from nautilus_trader.persistence import ParquetDataCatalog


SYMBOL = "NVDA"
BAR_TYPE = BarType.from_str("NVDA-PERP.LIGHTER-1-MINUTE-LAST-EXTERNAL")
NEWS_TYPE = DataType(GridNewsEvent.__name__)
NEWS_CLIENT = ClientId("GRIDNEWS")
CATALOG_PATH = Path("nvda_news_burst_catalog")
HISTORY = timedelta(days=14)
LIVE_NEWS_HISTORY = timedelta(days=1)
NEWS_LIMIT = 30_000
REQUESTS_PER_SECOND = 2

MINUTE = 60_000_000_000
BURST_WINDOW = 15 * MINUTE
BASELINE_WINDOW = 180 * MINUTE
LOOKBACK = BURST_WINDOW + BASELINE_WINDOW
MIN_HEADLINES = 8
MIN_RATIO = 3
COOLDOWN = 60 * MINUTE
HORIZONS = (-15, 1, 5, 15)
BPS = Decimal(10_000)
SATURDAY = 5


@dataclass
class Burst:
    """
    Record one burst and the price moves around it in basis points.
    """

    ts: int
    headlines: int
    expected: float
    title: str
    moves: dict[int, Decimal] = field(default_factory=dict)


class NewsBurstConfig(DataActorConfig):
    """
    Choose between streamed and replayed data.
    """

    def __init__(self, *, live: bool) -> None:
        """
        Set the data source.
        """
        super().__init__()
        self.live = live


class NewsBurstDetector(DataActor):
    """
    Flag bursts of distinct NVDA headlines and measure the price around each one.
    """

    def __init__(self, config: NewsBurstConfig) -> None:
        """
        Start with no headlines.
        """
        super().__init__(config)
        self.live = config.live
        self.first_seen: dict[str, int] = {}
        self.bursts: list[Burst] = []
        self.ready_at = 0

    def on_start(self) -> None:
        """
        Subscribe to news and bars, then request the recent past when live.
        """
        self.ready_at = self.clock.timestamp_ns() + LOOKBACK
        self.subscribe_bars(BAR_TYPE)

        if not self.live:
            self.subscribe_data(NEWS_TYPE)
            return

        self.subscribe_data(NEWS_TYPE, client_id=NEWS_CLIENT, params={"symbol": SYMBOL})
        end = self.clock.utc_now()
        self.request_bars(BAR_TYPE, start=end - timedelta(hours=1), end=end)

        # Requests select by publication time, which can be hours before the catalog time
        self.request_data(
            NEWS_TYPE,
            client_id=NEWS_CLIENT,
            start=end - LIVE_NEWS_HISTORY,
            end=end,
            limit=NEWS_LIMIT,
            params={"symbols": SYMBOL},
        )

    def on_stop(self) -> None:
        """
        Clear the live news subscription.
        """
        if self.live:
            self.unsubscribe_data(NEWS_TYPE, client_id=NEWS_CLIENT)

    def on_data_response(self, response: DataResponse) -> None:
        """
        Log a failed request.
        """
        if response.failure_reason is not None:
            self.log.error(response.failure_reason)

    def on_historical_data(self, data: list[CustomData]) -> None:
        """
        Put recent news before the headlines streamed so far and start detecting.
        """
        streamed, self.first_seen = self.first_seen, {}

        for item in with_catalog_time(data):
            if is_company_article(item.data):
                self.add_headline(item.data.title, item.ts_init)

        for title, ts in streamed.items():
            self.add_headline(title, ts)

        self.ready_at = self.clock.timestamp_ns()
        count = sum(ts > self.ready_at - LOOKBACK for ts in self.first_seen.values())
        message = f"Ready with {count} recent headlines"
        self.log.info(message)

    def on_data(self, data: CustomData) -> None:
        """
        Add a headline and check for a burst.
        """
        now = data.ts_init
        if not is_company_article(data.data) or not self.add_headline(data.data.title, now):
            return

        if now < self.ready_at:
            return

        if self.bursts and now - self.bursts[-1].ts < COOLDOWN:
            return

        recent, expected = count_headlines(self.first_seen.values(), now)
        if recent >= MIN_HEADLINES and recent >= MIN_RATIO * expected:
            self.record_burst(Burst(now, recent, expected, data.data.title))

    def add_headline(self, title: str, ts: int) -> bool:
        """
        Forget old headlines, then return whether this one is new.
        """
        self.first_seen = {
            known: first for known, first in self.first_seen.items() if first > ts - LOOKBACK
        }
        title = title.strip().casefold()
        if title in self.first_seen:
            return False
        self.first_seen[title] = ts
        return True

    def record_burst(self, burst: Burst) -> None:
        """
        Store a burst and schedule one price check after the last horizon.
        """
        self.bursts.append(burst)
        message = (
            f"Burst: {burst.headlines} headlines, {burst.expected:.1f} expected, "
            f"latest: {burst.title}"
        )
        self.log.info(message)

        # A live bar arrives only after the next one opens, so allow an extra minute
        self.clock.set_time_alert_ns(
            f"burst-{burst.ts}",
            burst.ts + (max(HORIZONS) + 1) * MINUTE,
            lambda _: self.measure_moves(burst),
        )

    def measure_moves(self, burst: Burst) -> None:
        """
        Measure the move over each horizon from the cached bars.
        """
        closes = closes_by_time(self.cache.bars(BAR_TYPE) or [])
        for minutes in HORIZONS:
            move = price_move(closes, burst.ts, minutes)
            if move is not None:
                burst.moves[minutes] = move

        moves = ", ".join(f"{m:+}m {move:+.1f} bps" for m, move in burst.moves.items())
        message = f"Moves around the burst: {moves or 'no prices'}"
        self.log.info(message)


def is_company_article(event: GridNewsEvent) -> bool:
    """
    Return whether an item is an article about the company alone.
    """
    # The stream can send press releases, but the history request returns none
    return event.kind == "article" and event.symbols == [SYMBOL]


def count_headlines(arrivals: Iterable[int], now: int) -> tuple[int, float]:
    """
    Return the recent headline count and the count that the baseline predicts.
    """
    ages = [now - ts for ts in arrivals]
    recent = sum(age < BURST_WINDOW for age in ages)
    baseline = sum(BURST_WINDOW <= age < LOOKBACK for age in ages)
    return recent, baseline * BURST_WINDOW / BASELINE_WINDOW


def closes_by_time(bars: Sequence[Bar]) -> dict[int, Decimal]:
    """
    Map the time each bar closed to its closing price.
    """
    # Lighter sets `ts_event` to the open, and a streamed bar's `ts_init` to its arrival
    return {bar.ts_event + MINUTE: bar.close.as_decimal() for bar in bars}


def price_move(closes: dict[int, Decimal], ts: int, minutes: int) -> Decimal | None:
    """
    Return the move in basis points between `ts` and an offset from it, in time order.
    """
    start, end = sorted((ts, ts + minutes * MINUTE))
    first = closes.get(start // MINUTE * MINUTE)
    last = closes.get(end // MINUTE * MINUTE)
    if first is None or last is None:
        return None
    return (last / first - 1) * BPS


def with_catalog_time(items: list[CustomData]) -> list[CustomData]:
    """
    Set each `ts_init` to the catalog time, and drop items that the live stream omits.
    """
    events = [
        item.data for item in items if item.data.cataloged_at is not None and not item.data.withheld
    ]
    events.sort(key=lambda event: event.cataloged_at)
    return [
        CustomData(
            NEWS_TYPE,
            GridNewsEvent(
                id=event.id,
                kind=event.kind,
                title=event.title,
                symbols=event.symbols,
                ts_event=event.ts_event,
                ts_init=event.cataloged_at,
                source=event.source,
                published_at=event.published_at,
                published_at_basis=event.published_at_basis,
                detected_at=event.detected_at,
                cataloged_at=event.cataloged_at,
            ),
        )
        for event in events
    ]


class HistoryDownloader(DataActor):
    """
    Request news and bars, then stop the node.
    """

    def __init__(self) -> None:
        """
        Start with no data.
        """
        super().__init__()
        self.news: list[CustomData] = []
        self.bars: list[Bar] = []
        self.failures: list[str] = []

    def on_start(self) -> None:
        """
        Request the full period for both datasets.
        """
        end = self.clock.utc_now()
        start = end - HISTORY
        news_id = self.request_data(
            NEWS_TYPE,
            client_id=NEWS_CLIENT,
            start=start,
            end=end,
            limit=NEWS_LIMIT,
            params={"symbols": SYMBOL},
        )
        bars_id = self.request_bars(BAR_TYPE, start=start, end=end)
        self.request_join(
            [news_id, bars_id],
            callback=lambda _: self.shutdown_system("Download finished"),
        )

    def on_data_response(self, response: DataResponse) -> None:
        """
        Record a failed request.
        """
        if response.failure_reason is not None:
            self.failures.append(response.failure_reason)

    def on_historical_data(self, data: list[CustomData]) -> None:
        """
        Collect news.
        """
        self.news.extend(data)

    def on_historical_bars(self, bars: Sequence[Bar]) -> None:
        """
        Collect bars.
        """
        self.bars.extend(bars)


def build_node(api_key: str) -> LiveNode:
    """
    Build a node with GridNews and public Lighter data.
    """
    return (
        LiveNode.builder("NVDA-NEWS-BURST", TraderId("TESTER-001"), Environment.LIVE)
        .with_load_state(False)
        .with_save_state(False)
        .with_reconciliation(False)
        .with_timeout_portfolio_secs(0)
        .with_delay_post_stop_secs(6)
        .add_data_client(
            str(NEWS_CLIENT),
            GridNewsDataClientFactory(),
            GridNewsDataClientConfig(
                api_key=api_key,
                max_requests_per_second=REQUESTS_PER_SECOND,
            ),
        )
        .add_data_client(
            LIGHTER,
            LighterDataClientFactory(),
            LighterDataClientConfig(environment=LighterEnvironment.MAINNET),
        )
        .build()
    )


def download(api_key: str) -> None:
    """
    Save two weeks of news and bars to a local catalog.
    """
    if CATALOG_PATH.exists():
        raise SystemExit(f"{CATALOG_PATH} exists. Move or delete it to download again.")

    node = build_node(api_key)
    downloader = HistoryDownloader()
    node.add_actor(downloader)
    node.run()

    if downloader.failures:
        raise SystemExit(f"Download failed: {'; '.join(downloader.failures)}")

    if not downloader.news or not downloader.bars:
        raise SystemExit("Download stopped before both datasets arrived")

    if len(downloader.news) == NEWS_LIMIT:
        raise SystemExit(f"Received the limit of {NEWS_LIMIT} items. Shorten HISTORY.")

    news = with_catalog_time(downloader.news)
    # An early catalog time would start the replay, and its warm-up, before the other data
    first_bar = downloader.bars[0].ts_init
    news = [item for item in news if item.ts_init >= first_bar]
    if not news:
        raise SystemExit("None of the downloaded news can be replayed")

    CATALOG_PATH.mkdir()
    catalog = ParquetDataCatalog(str(CATALOG_PATH))
    catalog.write_instruments([node.cache.instrument(BAR_TYPE.instrument_id)])
    catalog.write_bars(downloader.bars)
    catalog.write_custom_data(news)
    print(f"Saved {len(news):,} news items and {len(downloader.bars):,} bars to {CATALOG_PATH}")


def backtest() -> None:
    """
    Replay the catalog through the detector and print each burst.
    """
    instrument, bars, news = load_catalog()
    print_results(run_backtest(instrument, bars, news), bars)


def load_catalog() -> tuple[CryptoPerpetual, list[Bar], list[CustomData]]:
    """
    Load the downloaded instrument, bars, and news.
    """
    if not CATALOG_PATH.exists():
        raise SystemExit("No catalog found. Run the download command first.")

    catalog = ParquetDataCatalog(str(CATALOG_PATH))
    news = catalog.query_custom_data(NautilusDataType.Custom(GridNewsEvent.__name__))
    return catalog.instruments()[0], catalog.query_bars(), news


def run_backtest(
    instrument: CryptoPerpetual,
    bars: Sequence[Bar],
    news: list[CustomData],
) -> list[Burst]:
    """
    Return the bursts found in the replayed data.
    """
    engine = BacktestEngine(
        BacktestEngineConfig(
            logging=LoggerConfig(stdout_level=LogLevel.WARNING),
            run_analysis=False,
        ),
    )

    try:
        engine.add_venue(
            venue=instrument.id.venue,
            oms_type=OmsType.NETTING,
            account_type=AccountType.MARGIN,
            starting_balances=[Money.from_str("10_000 USDC")],
            fee_model=MakerTakerFeeModel(maker_rate=Decimal(0), taker_rate=Decimal(0)),
        )
        engine.add_instrument(instrument)
        engine.add_data(bars)
        engine.add_data(news)
        detector = NewsBurstDetector(NewsBurstConfig(live=False))
        engine.add_actor(detector)
        engine.run()
        return detector.bursts
    finally:
        engine.dispose()


def typical_moves(closes: dict[int, Decimal], bursts: list[Burst]) -> dict[int, Decimal]:
    """
    Return the median size of each move on weekdays, in the hours that had bursts.
    """
    hours = {unix_nanos_to_dt(burst.ts).hour for burst in bursts}
    times = [
        ts
        for ts in closes
        if (time := unix_nanos_to_dt(ts)).hour in hours and time.weekday() < SATURDAY
    ]
    return {
        minutes: median(
            abs(move) for ts in times if (move := price_move(closes, ts, minutes)) is not None
        )
        for minutes in HORIZONS
    }


def print_results(bursts: list[Burst], bars: Sequence[Bar]) -> None:
    """
    Print each burst, then compare the median size of the moves with typical ones.
    """
    print(f"{'Burst (UTC)':<16}  News  Expected" + "".join(f"{f'{m:+}m':>8}" for m in HORIZONS))

    for burst in bursts:
        time = f"{unix_nanos_to_dt(burst.ts):%Y-%m-%d %H:%M}"
        moves = "".join(
            f"{burst.moves[m]:>+8.1f}" if m in burst.moves else f"{'-':>8}" for m in HORIZONS
        )
        print(f"{time}  {burst.headlines:>4}  {burst.expected:>8.1f}{moves}")

    measured = [burst for burst in bursts if len(burst.moves) == len(HORIZONS)]
    if not measured:
        print("No burst has a price for every horizon")
        return

    after_bursts = {m: median(abs(burst.moves[m]) for burst in measured) for m in HORIZONS}
    typical = typical_moves(closes_by_time(bars), measured)
    print(f"\nMedian size of the move in basis points, {len(measured)} bursts")

    for name, sizes in [("Around bursts", after_bursts), ("Typical", typical)]:
        print(f"{name:<32}" + "".join(f"{sizes[m]:>8.1f}" for m in HORIZONS))


def live(api_key: str) -> None:
    """
    Run the detector on streamed news until interrupted.
    """
    node = build_node(api_key)
    node.add_actor(NewsBurstDetector(NewsBurstConfig(live=True)))
    node.run()


def main() -> None:
    """
    Run one step of the tutorial.
    """
    parser = argparse.ArgumentParser(description="Detect bursts of NVDA news")
    parser.add_argument("command", choices=["download", "backtest", "live"])
    command = parser.parse_args().command

    if command == "backtest":
        backtest()
        return

    api_key = os.environ.get("GRIDNEWS_API_KEY") or getpass("GridNews API key: ")
    if command == "download":
        download(api_key)
    else:
        live(api_key)


if __name__ == "__main__":
    main()
