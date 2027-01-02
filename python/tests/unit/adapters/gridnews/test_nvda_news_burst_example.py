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
Tests for the GridNews NVDA news burst example.
"""

import importlib.util
from collections.abc import Callable
from datetime import UTC
from datetime import datetime
from decimal import Decimal
from pathlib import Path
from types import ModuleType
from types import SimpleNamespace

import pytest

from nautilus_trader.adapters.gridnews import GridNewsEvent
from nautilus_trader.model import Bar
from nautilus_trader.model import CryptoPerpetual
from nautilus_trader.model import Currency
from nautilus_trader.model import CurrencyType
from nautilus_trader.model import CustomData
from nautilus_trader.model import DataType
from nautilus_trader.model import Price
from nautilus_trader.model import Quantity
from nautilus_trader.model import Symbol


SECOND = 1_000_000_000
MINUTE = 60 * SECOND
MONDAY = 1_797_811_200 * SECOND  # 2026-12-21 00:00 UTC
BURST = MONDAY + 200 * MINUTE


@pytest.fixture(scope="module")
def example() -> ModuleType:
    """
    Load the example program.
    """
    path = (
        Path(__file__).resolve().parents[5]
        / "examples"
        / "live"
        / "gridnews"
        / "nvda_news_burst.py"
    )
    spec = importlib.util.spec_from_file_location("nvda_news_burst_example", path)
    assert spec is not None
    assert spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


@pytest.fixture
def instrument(example: ModuleType) -> CryptoPerpetual:
    """
    Provide the Lighter NVDA perpetual.
    """
    usdc = Currency.from_str("USDC")

    return CryptoPerpetual(
        instrument_id=example.BAR_TYPE.instrument_id,
        raw_symbol=Symbol("NVDA"),
        base_currency=Currency("NVDA", 8, 0, "NVDA", CurrencyType.CRYPTO),
        quote_currency=usdc,
        settlement_currency=usdc,
        is_inverse=False,
        price_precision=3,
        size_precision=3,
        price_increment=Price.from_str("0.001"),
        size_increment=Quantity.from_str("0.001"),
        ts_event=0,
        ts_init=0,
    )


def news(
    title: str,
    ts: int,
    symbols: tuple[str, ...] = ("NVDA",),
    *,
    kind: str = "article",
    cataloged_at: int | None = None,
    withheld: bool = False,
) -> CustomData:
    """
    Build one news item that arrives at `ts`.
    """
    event = GridNewsEvent(
        id=f"{title}-{ts}",
        kind=kind,
        title=title,
        symbols=symbols,
        ts_event=ts,
        ts_init=ts,
        cataloged_at=cataloged_at,
        withheld=withheld,
    )

    return CustomData(DataType(GridNewsEvent.__name__), event)


def headlines(name: str, count: int, start: int, step: int) -> list[CustomData]:
    """
    Build distinct headlines at a fixed interval.
    """
    return [news(f"{name} {i}", start + i * step) for i in range(count)]


def minute_bars(example: ModuleType, closes: dict[int, str]) -> list[Bar]:
    """
    Build 300 bars that close at 100 except where given, and arrive 30 seconds late.
    """
    bars = []

    for minute in range(1, 301):
        price = Price.from_str(closes.get(minute, "100.000"))
        close = MONDAY + minute * MINUTE
        size = Quantity.from_str("1.000")
        bars.append(
            Bar(
                example.BAR_TYPE,
                price,
                price,
                price,
                price,
                size,
                close - MINUTE,
                close + 30 * SECOND,
            ),
        )
    return bars


def test_backtest_flags_burst_and_measures_moves(
    example: ModuleType,
    instrument: CryptoPerpetual,
) -> None:
    """
    Count distinct single-symbol articles, then measure each horizon from the burst.
    """
    bars = minute_bars(
        example,
        {185: "80.000", 200: "100.000", 201: "101.000", 205: "98.000", 215: "104.000"},
    )

    items = [
        *headlines("baseline", 12, MONDAY + 10 * MINUTE, 15 * MINUTE),
        *headlines("burst", 7, BURST - 30 * SECOND, SECOND),
        news(" BURST 0 ", BURST - 20 * SECOND),
        news("NVDA and AMD", BURST - 10 * SECOND, ("NVDA", "AMD")),
        news("release", BURST - 10 * SECOND, kind="press_release"),
        news("eighth", BURST + SECOND),
        *headlines("cooldown", 8, BURST + 50 * MINUTE, SECOND),
    ]

    bursts = example.run_backtest(instrument, bars, items)

    assert [(b.ts, b.headlines, b.expected, b.title) for b in bursts] == [
        (BURST + SECOND, 8, 1.0, "eighth"),
    ]
    assert bursts[0].moves == {
        -15: Decimal(2500),
        1: Decimal(100),
        5: Decimal(-200),
        15: Decimal(400),
    }


def test_backtest_flags_bursts_at_exact_ratio_and_cooldown(
    example: ModuleType,
    instrument: CryptoPerpetual,
) -> None:
    """
    Accept exactly three times the expected count, and a burst exactly an hour later.
    """
    first = BURST - 7 * SECOND

    items = [
        *headlines("baseline", 32, MONDAY + 10 * MINUTE, MINUTE),
        *headlines("first", 8, first, SECOND),
        *headlines("second", 8, first + 60 * MINUTE, SECOND),
    ]

    bursts = example.run_backtest(instrument, minute_bars(example, {}), items)

    assert [(b.ts, b.headlines, b.expected) for b in bursts] == [
        (BURST, 8, 32 / 12),
        (BURST + 60 * MINUTE, 8, 8 / 12),
    ]


@pytest.mark.parametrize(
    ("baseline", "recent", "start"),
    [
        pytest.param(12, 7, BURST, id="too-few-headlines"),
        pytest.param(36, 8, BURST, id="below-ratio"),
        pytest.param(12, 8, MONDAY + 190 * MINUTE, id="warming-up"),
    ],
)
def test_backtest_ignores_ordinary_news(
    example: ModuleType,
    instrument: CryptoPerpetual,
    baseline: int,
    recent: int,
    start: int,
) -> None:
    """
    Stay quiet when any one condition for a burst fails.
    """
    spacing = 175 * MINUTE // baseline

    items = [
        *headlines("baseline", baseline, MONDAY + 9 * MINUTE, spacing),
        *headlines("recent", recent, start, SECOND),
    ]

    assert example.run_backtest(instrument, minute_bars(example, {}), items) == []


def test_history_ends_warm_up_and_keeps_first_arrival(
    example: ModuleType,
    instrument: CryptoPerpetual,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """
    Detect as soon as history arrives, without counting a repeated headline again.
    """
    now = MONDAY + 2 * MINUTE

    history = [
        news("baseline", now, cataloged_at=MONDAY - 60 * MINUTE),
        news("NVDA and AMD", now, ("NVDA", "AMD"), cataloged_at=MONDAY - 60 * MINUTE),
        *[news(f"burst {i}", now, cataloged_at=MONDAY - (i + 1) * SECOND) for i in range(7)],
    ]

    class WarmDetector(example.NewsBurstDetector):
        def on_start(self) -> None:
            super().on_start()
            self.on_historical_data(history)

    monkeypatch.setattr(example, "NewsBurstDetector", WarmDetector)
    items = [news("burst 0", now), news("baseline", now + 1), news("eighth", now + 2)]

    bursts = example.run_backtest(instrument, minute_bars(example, {}), items)

    assert [(b.ts, b.headlines, b.expected) for b in bursts] == [(now + 2, 8, 1 / 12)]


@pytest.mark.parametrize(
    ("minutes_earlier", "headlines_counted", "expected"),
    [
        pytest.param(195, 9, 0.0, id="earlier-copy-expired"),
        pytest.param(60, 8, 1 / 12, id="earlier-copy-in-baseline"),
    ],
)
def test_history_goes_before_headlines_streamed_ahead_of_it(
    example: ModuleType,
    instrument: CryptoPerpetual,
    monkeypatch: pytest.MonkeyPatch,
    minutes_earlier: int,
    headlines_counted: int,
    expected: float,
) -> None:
    """
    Date a repeated headline by its earlier copy, unless that copy is too old.
    """
    now = MONDAY + 2 * MINUTE

    history = [
        news("repeat", now, cataloged_at=now - minutes_earlier * MINUTE),
        *[news(f"burst {i}", now, cataloged_at=now - (i + 1) * SECOND) for i in range(7)],
    ]

    class LateHistoryDetector(example.NewsBurstDetector):
        def on_data(self, data: CustomData) -> None:
            super().on_data(data)
            if data.data.title == "repeat":
                self.on_historical_data(history)

    monkeypatch.setattr(example, "NewsBurstDetector", LateHistoryDetector)
    items = [news("repeat", now), news("last", now + 1)]

    bursts = example.run_backtest(instrument, minute_bars(example, {}), items)

    assert [(b.ts, b.headlines, b.expected) for b in bursts] == [
        (now + 1, headlines_counted, expected),
    ]


def test_live_run_subscribes_before_requesting_recent_history(example: ModuleType) -> None:
    """
    Reach back far enough to include news that was cataloged late.
    """
    end = datetime(2026, 12, 21, 12, tzinfo=UTC)
    calls = []

    def record(name: str) -> Callable[..., None]:
        return lambda data_type, **kwargs: calls.append((name, data_type, kwargs))

    detector = SimpleNamespace(
        live=True,
        clock=SimpleNamespace(timestamp_ns=lambda: 0, utc_now=lambda: end),
        subscribe_bars=record("subscribe_bars"),
        subscribe_data=record("subscribe_data"),
        request_bars=record("request_bars"),
        request_data=record("request_data"),
        unsubscribe_data=record("unsubscribe_data"),
    )

    example.NewsBurstDetector.on_start(detector)
    example.NewsBurstDetector.on_stop(detector)

    client = {"client_id": example.NEWS_CLIENT}
    assert calls == [
        ("subscribe_bars", example.BAR_TYPE, {}),
        ("subscribe_data", example.NEWS_TYPE, {**client, "params": {"symbol": "NVDA"}}),
        (
            "request_bars",
            example.BAR_TYPE,
            {"start": datetime(2026, 12, 21, 11, tzinfo=UTC), "end": end},
        ),
        (
            "request_data",
            example.NEWS_TYPE,
            {
                **client,
                "start": datetime(2026, 12, 20, 12, tzinfo=UTC),
                "end": end,
                "limit": example.NEWS_LIMIT,
                "params": {"symbols": "NVDA"},
            },
        ),
        ("unsubscribe_data", example.NEWS_TYPE, client),
    ]


def test_with_catalog_time_keeps_streamable_items_in_catalog_order(example: ModuleType) -> None:
    """
    Replay items at their catalog time and drop those a live subscriber cannot receive.
    """
    items = [
        news("later", 9, cataloged_at=5),
        news("earlier", 9, cataloged_at=3),
        news("withheld", 9, cataloged_at=4, withheld=True),
        news("uncataloged", 9),
    ]

    retimed = example.with_catalog_time(items)

    assert [(item.data.title, item.ts_init, item.data.ts_event) for item in retimed] == [
        ("earlier", 3, 9),
        ("later", 5, 9),
    ]


def test_closes_use_bar_open_when_streamed_bar_arrives_late(example: ModuleType) -> None:
    """
    Place a streamed bar at its close, not at its arrival.
    """
    price, size = Price.from_str("101.000"), Quantity.from_str("1.000")

    bar = Bar(
        example.BAR_TYPE,
        price,
        price,
        price,
        price,
        size,
        MONDAY,
        MONDAY + MINUTE + 5 * SECOND,
    )

    assert example.closes_by_time([bar]) == {MONDAY + MINUTE: Decimal(101)}


def test_price_move_needs_both_prices(example: ModuleType) -> None:
    """
    Return no move when the market has no bar at either end.
    """
    closes = {MONDAY: Decimal(100), MONDAY + MINUTE: Decimal(99)}

    assert example.price_move(closes, MONDAY + SECOND, 1) == Decimal(-100)
    assert example.price_move(closes, MONDAY + SECOND, 5) is None
    assert example.price_move(closes, MONDAY + SECOND, -15) is None


def test_typical_moves_use_weekday_hours_with_bursts(example: ModuleType) -> None:
    """
    Exclude weekends and hours without bursts from the comparison.
    """
    hour = 60 * MINUTE
    day = 24 * hour
    closes = {}
    for start, last in [
        (MONDAY, Decimal(101)),
        (MONDAY + 2 * hour, Decimal(150)),
        (MONDAY - day, Decimal(200)),
    ]:
        closes |= {start + m * MINUTE: Decimal(100) for m in range(-15, 1)}
        closes |= {start + m * MINUTE: last for m in range(1, 16)}
    burst = example.Burst(MONDAY + SECOND, 8, 1.0, "burst")

    typical = example.typical_moves(closes, [burst])

    assert typical[1] == 0
    assert typical[15] == Decimal(100)


def test_download_saves_data_that_backtest_loads(
    example: ModuleType,
    instrument: CryptoPerpetual,
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
) -> None:
    """
    Leave out news cataloged before the first bar, which would start the warm-up early.
    """
    bars = minute_bars(example, {1: "99.000", 300: "101.000"})
    first_bar = bars[0].ts_init

    def add_actor(downloader: SimpleNamespace) -> None:
        downloader.bars.extend(bars)
        downloader.news.extend(
            news(title, BURST, cataloged_at=ts)
            for title, ts in [
                ("later", first_bar + 1),
                ("first", first_bar),
                ("early", first_bar - 1),
            ]
        )

    cache = SimpleNamespace(instrument={instrument.id: instrument}.get)
    node = SimpleNamespace(add_actor=add_actor, run=lambda: None, cache=cache)
    monkeypatch.setattr(example, "CATALOG_PATH", tmp_path / "catalog")
    monkeypatch.setattr(example, "build_node", lambda _: node)

    example.download("test-key")
    loaded_instrument, loaded_bars, loaded_news = example.load_catalog()

    assert loaded_instrument.to_dict() == instrument.to_dict()
    assert loaded_bars == bars
    assert [(item.data.title, item.ts_init) for item in loaded_news] == [
        ("first", first_bar),
        ("later", first_bar + 1),
    ]


@pytest.mark.parametrize(
    ("failures", "count", "message"),
    [
        pytest.param(["quota exceeded"], 1, "Download failed: quota exceeded", id="failed"),
        pytest.param([], 0, "before both datasets arrived", id="interrupted"),
        pytest.param([], 2, "Received the limit of 2 items", id="truncated"),
        pytest.param([], 1, "None of the downloaded news can be replayed", id="uncataloged"),
    ],
)
def test_download_saves_nothing_when_incomplete(
    example: ModuleType,
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
    failures: list[str],
    count: int,
    message: str,
) -> None:
    """
    Stop before writing a partial catalog.
    """

    def add_actor(downloader: SimpleNamespace) -> None:
        downloader.failures.extend(failures)
        downloader.news.extend(headlines("news", count, MONDAY, SECOND))
        downloader.bars.extend(minute_bars(example, {}))

    node = SimpleNamespace(add_actor=add_actor, run=lambda: None)
    path = tmp_path / "catalog"
    monkeypatch.setattr(example, "CATALOG_PATH", path)
    monkeypatch.setattr(example, "NEWS_LIMIT", 2)
    monkeypatch.setattr(example, "build_node", lambda _: node)

    with pytest.raises(SystemExit, match=message):
        example.download("test-key")

    assert not path.exists()
