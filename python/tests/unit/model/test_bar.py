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
Test bar behavior.
"""

import pickle
import re
import sys
from datetime import timedelta

import pytest

from nautilus_trader.model import AggregationSource
from nautilus_trader.model import AggressorSide
from nautilus_trader.model import Bar
from nautilus_trader.model import BarAggregation
from nautilus_trader.model import BarSpecification
from nautilus_trader.model import BarType
from nautilus_trader.model import InstrumentId
from nautilus_trader.model import Price
from nautilus_trader.model import PriceType
from nautilus_trader.model import Quantity
from nautilus_trader.model import Symbol
from nautilus_trader.model import TradeId
from nautilus_trader.model import TradeTick
from nautilus_trader.model import Venue


@pytest.fixture
def one_min_bid() -> object:
    """
    One min bid.
    """
    return BarSpecification(1, BarAggregation.MINUTE, PriceType.BID)


@pytest.fixture
def audusd_1_min_bid(audusd_id: InstrumentId, one_min_bid: object) -> object:
    """
    Audusd 1 min bid.
    """
    return BarType(audusd_id, one_min_bid)


def test_bar_to_trade_ticks() -> None:
    """
    Match the Rust conversion case for volume between size increments.
    """
    bar_type = BarType.from_str("TEST.SIM-1-MINUTE-LAST-EXTERNAL")

    bar = Bar(
        bar_type,
        Price.from_str("7.20"),
        Price.from_str("11.40"),
        Price.from_str("6.10"),
        Price.from_str("9.30"),
        Quantity.from_str("0.11"),
        1_000,
        1_001,
    )

    expected = [
        TradeTick(
            bar_type.instrument_id,
            Price.from_str(price),
            Quantity.from_str(size),
            AggressorSide.NO_AGGRESSOR,
            TradeId(f"B-00000000000003e800000000000003e9-{leg}"),
            1_000,
            1_001,
        )
        for leg, price, size in [
            ("0", "7.20", "0.02"),
            ("1", "11.40", "0.02"),
            ("2", "6.10", "0.02"),
            ("3", "9.30", "0.04"),
        ]
    ]

    ticks = bar.to_trade_ticks(Quantity.from_str("0.02"))

    assert ticks == expected
    assert [(tick.price.precision, tick.size.precision) for tick in ticks] == [(2, 2)] * 4
    with pytest.raises(ValueError, match="Size increment must be positive"):
        bar.to_trade_ticks(Quantity.from_str("0.00"))


def test_bar_spec_equality() -> None:
    """
    Test bar spec equality.
    """
    spec1 = BarSpecification(1, BarAggregation.MINUTE, PriceType.BID)
    spec2 = BarSpecification(1, BarAggregation.MINUTE, PriceType.BID)
    spec3 = BarSpecification(1, BarAggregation.MINUTE, PriceType.ASK)

    assert spec1 == spec2
    assert spec1 != spec3


@pytest.mark.parametrize(("source", "value"), [("MARK", 5), ("INDEX", 6)])
def test_reference_price_bars_cannot_be_converted_to_trades(source: str, value: int) -> None:
    """
    Parse reference price bar types and reject synthetic trade conversion.
    """
    external = f"TEST.SIM-1-MINUTE-{source}-EXTERNAL"
    internal = f"TEST.SIM-5-MINUTE-{source}-INTERNAL@1-MINUTE-EXTERNAL"
    price_type = getattr(PriceType, source)
    bar_type = BarType.from_str(external)
    price = Price.from_str("7.20")
    bar = Bar(bar_type, price, price, price, price, Quantity.from_str("0.00"), 1_000, 1_001)

    assert price_type.value == value
    assert bar_type.spec.price_type == price_type
    assert str(bar_type) == external
    assert str(BarType.from_str(internal)) == internal
    with pytest.raises(ValueError, match="Synthetic trades require a LAST bar"):
        bar.to_trade_ticks(Quantity.from_str("0.02"))


def test_bar_spec_hash_and_str() -> None:
    """
    Test bar spec hash and str.
    """
    spec = BarSpecification(1, BarAggregation.MINUTE, PriceType.BID)

    assert isinstance(hash(spec), int)
    assert str(spec) == "1-MINUTE-BID"


def test_bar_spec_properties() -> None:
    """
    Test bar spec properties.
    """
    spec = BarSpecification(1, BarAggregation.HOUR, PriceType.BID)

    assert spec.step == 1
    assert spec.aggregation == BarAggregation.HOUR
    assert spec.price_type == PriceType.BID


@pytest.mark.parametrize(
    ("step", "aggregation", "expected_str"),
    [
        (1, BarAggregation.MINUTE, "1-MINUTE-BID"),
        (5, BarAggregation.MINUTE, "5-MINUTE-BID"),
        (100, BarAggregation.TICK, "100-TICK-BID"),
        (1, BarAggregation.HOUR, "1-HOUR-BID"),
        (1, BarAggregation.DAY, "1-DAY-BID"),
    ],
)
def test_bar_spec_str_with_various_aggregations(
    step: object,
    aggregation: object,
    expected_str: object,
) -> None:
    """
    Test bar spec str with various aggregations.
    """
    spec = BarSpecification(step, aggregation, PriceType.BID)
    assert str(spec) == expected_str


@pytest.mark.parametrize(
    ("step", "aggregation", "expected_msg"),
    [
        (
            12,
            BarAggregation.MILLISECOND,
            "Invalid step in bar_type.spec.step: 12 for aggregation=MILLISECOND. "
            "step must evenly divide 1000",
        ),
        (
            1000,
            BarAggregation.MILLISECOND,
            "Invalid step in bar_type.spec.step: 1000 for aggregation=MILLISECOND. "
            "step must not be 1000",
        ),
        (
            50,
            BarAggregation.SECOND,
            "Invalid step in bar_type.spec.step: 50 for aggregation=SECOND. "
            "step must evenly divide 60",
        ),
        (
            60,
            BarAggregation.MINUTE,
            "Invalid step in bar_type.spec.step: 60 for aggregation=MINUTE. step must not be 60",
        ),
        (
            13,
            BarAggregation.HOUR,
            "Invalid step in bar_type.spec.step: 13 for aggregation=HOUR. "
            "step must evenly divide 24",
        ),
        (
            5,
            BarAggregation.MONTH,
            "Invalid step in bar_type.spec.step: 5 for aggregation=MONTH. "
            "step must evenly divide 12",
        ),
    ],
)
def test_bar_spec_invalid_periodic_step(
    step: object,
    aggregation: object,
    expected_msg: object,
) -> None:
    """
    Test bar spec invalid periodic step.
    """
    with pytest.raises(ValueError, match=expected_msg):
        BarSpecification(step, aggregation, PriceType.BID)


def test_bar_spec_12_month_round_trips() -> None:
    """
    Test bar spec 12 month round trips.
    """
    # 12-MONTH is a valid specification (OKX yearly candles)
    spec = BarSpecification(12, BarAggregation.MONTH, PriceType.LAST)

    assert BarSpecification.from_str(str(spec)) == spec


@pytest.mark.parametrize(
    ("step", "aggregation"),
    [
        (2, BarAggregation.DAY),
        (2, BarAggregation.WEEK),
        (7, BarAggregation.YEAR),
        (7, BarAggregation.TICK),
        (7, BarAggregation.TICK_IMBALANCE),
        (7, BarAggregation.TICK_RUNS),
        (7, BarAggregation.VOLUME),
        (7, BarAggregation.VOLUME_IMBALANCE),
        (7, BarAggregation.VOLUME_RUNS),
        (7, BarAggregation.VALUE),
        (7, BarAggregation.VALUE_IMBALANCE),
        (7, BarAggregation.VALUE_RUNS),
        (7, BarAggregation.RENKO),
    ],
)
def test_bar_spec_non_periodic_step_passes(step: object, aggregation: object) -> None:
    """
    Test bar spec non periodic step passes.
    """
    spec = BarSpecification(step, aggregation, PriceType.BID)

    assert spec.step == step
    assert spec.aggregation == aggregation
    assert spec.price_type == PriceType.BID


def test_bar_spec_from_str_rejects_invalid_periodic_step() -> None:
    """
    Test bar spec from str rejects invalid periodic step.
    """
    with pytest.raises(ValueError, match=r"Invalid step in bar_type\.spec\.step"):
        BarSpecification.from_str("60-MINUTE-BID")


@pytest.mark.parametrize(
    ("step", "aggregation", "expected_days"),
    [
        (213_503, BarAggregation.DAY, 213_503),
        (30_500, BarAggregation.WEEK, 213_500),
        (584, BarAggregation.YEAR, 213_160),
        (12, BarAggregation.MONTH, 360),
    ],
)
def test_bar_spec_max_interval_converts_without_panic(
    step: object,
    aggregation: object,
    expected_days: object,
) -> None:
    """
    Test bar spec max interval converts without panic.
    """
    spec = BarSpecification(step, aggregation, PriceType.LAST)
    parsed = BarSpecification.from_str(f"{step}-{aggregation.name}-LAST")

    interval = spec.timedelta
    interval_ns = spec.get_interval_ns()

    assert parsed == spec
    assert interval == timedelta(days=expected_days)
    assert interval_ns == expected_days * 86_400_000_000_000


@pytest.mark.parametrize(
    ("step", "aggregation"),
    [
        (213_504, BarAggregation.DAY),
        (30_501, BarAggregation.WEEK),
        (585, BarAggregation.YEAR),
        (sys.maxsize, BarAggregation.WEEK),
    ],
)
def test_bar_spec_rejects_unrepresentable_interval(step: object, aggregation: object) -> None:
    """
    Test bar spec rejects unrepresentable interval.
    """
    with pytest.raises(ValueError, match=r"Invalid step in bar_type\.spec\.step"):
        BarSpecification(step, aggregation, PriceType.LAST)

    with pytest.raises(ValueError, match=r"Invalid step in bar_type\.spec\.step"):
        BarSpecification.from_str(f"{step}-{aggregation.name.replace('_', '')}-LAST")


@pytest.mark.parametrize(
    ("step", "aggregation", "expected"),
    [
        (500, BarAggregation.MILLISECOND, timedelta(milliseconds=500)),
        (10, BarAggregation.SECOND, timedelta(seconds=10)),
        (5, BarAggregation.MINUTE, timedelta(minutes=5)),
        (1, BarAggregation.HOUR, timedelta(hours=1)),
        (1, BarAggregation.DAY, timedelta(days=1)),
    ],
)
def test_bar_spec_timedelta(step: object, aggregation: object, expected: object) -> None:
    """
    Test bar spec timedelta.
    """
    spec = BarSpecification(step, aggregation, PriceType.LAST)

    assert spec.timedelta == expected


def test_bar_type_equality(audusd_id: InstrumentId, one_min_bid: object) -> None:
    """
    Test bar type equality.
    """
    bt1 = BarType(audusd_id, one_min_bid)
    bt2 = BarType(audusd_id, one_min_bid)
    bt3 = BarType(InstrumentId(Symbol("GBP/USD"), Venue("SIM")), one_min_bid)

    assert bt1 == bt2
    assert bt1 != bt3


def test_bar_type_hash(audusd_id: InstrumentId, one_min_bid: object) -> None:
    """
    Test bar type hash.
    """
    bt = BarType(audusd_id, one_min_bid)
    assert isinstance(hash(bt), int)


def test_bar_type_str(audusd_id: InstrumentId, one_min_bid: object) -> None:
    """
    Test bar type str.
    """
    bt = BarType(audusd_id, one_min_bid)

    assert str(bt) == "AUD/USD.SIM-1-MINUTE-BID-EXTERNAL"


def test_bar_type_from_str() -> None:
    """
    Test bar type from str.
    """
    bar_type = BarType.from_str("AUD/USD.SIM-1-MINUTE-BID-INTERNAL")

    assert bar_type.spec.step == 1
    assert bar_type.spec.aggregation == BarAggregation.MINUTE
    assert bar_type.spec.price_type == PriceType.BID


@pytest.mark.parametrize(
    ("value", "expected"),
    [
        (
            "AUD/USD.IDEALPRO-1-MINUTE-BID-EXTERNAL",
            BarType(
                InstrumentId(Symbol("AUD/USD"), Venue("IDEALPRO")),
                BarSpecification(1, BarAggregation.MINUTE, PriceType.BID),
            ),
        ),
        (
            "GBP/USD.SIM-1000-TICK-MID-INTERNAL",
            BarType(
                InstrumentId(Symbol("GBP/USD"), Venue("SIM")),
                BarSpecification(1000, BarAggregation.TICK, PriceType.MID),
                AggregationSource.INTERNAL,
            ),
        ),
        (
            "AAPL.NYSE-1-HOUR-MID-INTERNAL",
            BarType(
                InstrumentId(Symbol("AAPL"), Venue("NYSE")),
                BarSpecification(1, BarAggregation.HOUR, PriceType.MID),
                AggregationSource.INTERNAL,
            ),
        ),
        (
            "ETHUSDT-PERP.BINANCE-100-TICK-LAST-INTERNAL",
            BarType(
                InstrumentId(Symbol("ETHUSDT-PERP"), Venue("BINANCE")),
                BarSpecification(100, BarAggregation.TICK, PriceType.LAST),
                AggregationSource.INTERNAL,
            ),
        ),
    ],
)
def test_bar_type_from_str_valid(value: object, expected: object) -> None:
    """
    Test bar type from str valid.
    """
    assert BarType.from_str(value) == expected


@pytest.mark.parametrize(
    "value",
    ["", "AUD/USD", "AUD/USD.IDEALPRO-1-MILLISECOND-BID", "AUD/USD.SIM-60-MINUTE-LAST-INTERNAL"],
)
def test_bar_type_from_str_invalid(value: object) -> None:
    """
    Test bar type from str invalid.
    """
    with pytest.raises(ValueError, match="Error parsing"):
        BarType.from_str(value)


def test_bar_type_from_str_invalid_composite_spec_step() -> None:
    """
    Test bar type from str invalid composite spec step.
    """
    input_str = "BTCUSDT-PERP.BINANCE-2-MINUTE-LAST-INTERNAL@60-MINUTE-EXTERNAL"

    with pytest.raises(ValueError, match="invalid token: '60' at position 5"):
        BarType.from_str(input_str)


def test_bar_type_from_str_with_utf8() -> None:
    """
    Test bar type from str with utf8.
    """
    bar_type = BarType.from_str("TËST-PÉRP.BINANCE-1-MINUTE-LAST-EXTERNAL")

    assert bar_type.spec == BarSpecification(1, BarAggregation.MINUTE, PriceType.LAST)
    assert str(bar_type) == "TËST-PÉRP.BINANCE-1-MINUTE-LAST-EXTERNAL"


def test_bar_type_composite() -> None:
    """
    Test bar type composite.
    """
    bt = BarType.from_str("BTCUSDT-PERP.BINANCE-2-MINUTE-LAST-INTERNAL@1-MINUTE-EXTERNAL")

    assert bt.is_composite()
    assert str(bt) == "BTCUSDT-PERP.BINANCE-2-MINUTE-LAST-INTERNAL@1-MINUTE-EXTERNAL"

    std = bt.standard()
    assert std.is_standard()
    assert str(std) == "BTCUSDT-PERP.BINANCE-2-MINUTE-LAST-INTERNAL"

    comp = bt.composite()
    assert comp.is_standard()
    assert str(comp) == "BTCUSDT-PERP.BINANCE-1-MINUTE-LAST-EXTERNAL"


def test_bar_fully_qualified_name() -> None:
    """
    Test bar fully qualified name.
    """
    assert Bar.fully_qualified_name() == "nautilus_trader.model:Bar"
    assert Bar.__module__ == "nautilus_trader.model"


def test_bar_construction(audusd_1_min_bid: object) -> None:
    """
    Test bar construction.
    """
    bar = Bar(
        bar_type=audusd_1_min_bid,
        open=Price.from_str("1.00001"),
        high=Price.from_str("1.00010"),
        low=Price.from_str("1.00000"),
        close=Price.from_str("1.00002"),
        volume=Quantity.from_int(100_000),
        ts_event=1,
        ts_init=2,
    )

    assert bar.bar_type == audusd_1_min_bid
    assert bar.open == Price.from_str("1.00001")
    assert bar.high == Price.from_str("1.00010")
    assert bar.low == Price.from_str("1.00000")
    assert bar.close == Price.from_str("1.00002")
    assert bar.volume == Quantity.from_int(100_000)
    assert bar.ts_event == 1
    assert bar.ts_init == 2


def test_bar_equality(audusd_1_min_bid: object) -> None:
    """
    Test bar equality.
    """
    bar1 = Bar(
        audusd_1_min_bid,
        Price.from_str("1.00001"),
        Price.from_str("1.00004"),
        Price.from_str("1.00001"),
        Price.from_str("1.00001"),
        Quantity.from_int(100_000),
        0,
        0,
    )

    bar2 = Bar(
        audusd_1_min_bid,
        Price.from_str("1.00000"),
        Price.from_str("1.00004"),
        Price.from_str("1.00000"),
        Price.from_str("1.00003"),
        Quantity.from_int(100_000),
        0,
        0,
    )

    assert bar1 == bar1
    assert bar1 != bar2


def test_bar_hash(audusd_1_min_bid: object) -> None:
    """
    Test bar hash.
    """
    bar = Bar(
        audusd_1_min_bid,
        Price.from_str("1.00001"),
        Price.from_str("1.00010"),
        Price.from_str("1.00000"),
        Price.from_str("1.00002"),
        Quantity.from_int(100_000),
        0,
        0,
    )

    assert isinstance(hash(bar), int)


def test_bar_str(audusd_1_min_bid: object) -> None:
    """
    Test bar str.
    """
    bar = Bar(
        audusd_1_min_bid,
        Price.from_str("1.00001"),
        Price.from_str("1.00004"),
        Price.from_str("1.00000"),
        Price.from_str("1.00003"),
        Quantity.from_int(100_000),
        0,
        0,
    )

    assert str(bar) == "AUD/USD.SIM-1-MINUTE-BID-EXTERNAL,1.00001,1.00004,1.00000,1.00003,100000,0"


def test_bar_validation_high_below_open(audusd_1_min_bid: object) -> None:
    """
    Test bar validation high below open.
    """
    with pytest.raises(ValueError, match="high >= open"):
        Bar(
            audusd_1_min_bid,
            Price.from_str("1.00001"),
            Price.from_str("1.00000"),
            Price.from_str("1.00000"),
            Price.from_str("1.00000"),
            Quantity.from_int(100_000),
            0,
            0,
        )


def test_bar_validation_high_below_low(audusd_1_min_bid: object) -> None:
    """
    Test bar validation high below low.
    """
    with pytest.raises(ValueError, match="high >= open"):
        Bar(
            audusd_1_min_bid,
            Price.from_str("1.00001"),
            Price.from_str("1.00000"),
            Price.from_str("1.00002"),
            Price.from_str("1.00003"),
            Quantity.from_int(100_000),
            0,
            0,
        )


def test_bar_validation_high_below_close(audusd_1_min_bid: object) -> None:
    """
    Test bar validation high below close.
    """
    with pytest.raises(ValueError, match="high >= close"):
        Bar(
            audusd_1_min_bid,
            Price.from_str("1.00000"),
            Price.from_str("1.00000"),
            Price.from_str("1.00000"),
            Price.from_str("1.00001"),
            Quantity.from_int(100_000),
            0,
            0,
        )


def test_bar_validation_low_above_open(audusd_1_min_bid: object) -> None:
    """
    Test bar validation low above open.
    """
    with pytest.raises(ValueError, match="low <= open"):
        Bar(
            audusd_1_min_bid,
            Price.from_str("0.99999"),
            Price.from_str("1.00000"),
            Price.from_str("1.00000"),
            Price.from_str("1.00000"),
            Quantity.from_int(100_000),
            0,
            0,
        )


def test_bar_validation_low_above_close(audusd_1_min_bid: object) -> None:
    """
    Test bar validation low above close.
    """
    with pytest.raises(ValueError, match="low <= close"):
        Bar(
            audusd_1_min_bid,
            Price.from_str("1.00000"),
            Price.from_str("1.00005"),
            Price.from_str("1.00000"),
            Price.from_str("0.99999"),
            Quantity.from_int(100_000),
            0,
            0,
        )


def test_bar_to_dict(audusd_1_min_bid: object) -> None:
    """
    Test bar to dict.
    """
    bar = Bar(
        audusd_1_min_bid,
        Price.from_str("1.00001"),
        Price.from_str("1.00004"),
        Price.from_str("1.00000"),
        Price.from_str("1.00003"),
        Quantity.from_int(100_000),
        0,
        0,
    )

    assert bar.to_dict() == {
        "type": "Bar",
        "bar_type": "AUD/USD.SIM-1-MINUTE-BID-EXTERNAL",
        "open": "1.00001",
        "high": "1.00004",
        "low": "1.00000",
        "close": "1.00003",
        "volume": "100000",
        "ts_event": 0,
        "ts_init": 0,
    }


def test_bar_from_dict_roundtrip(audusd_1_min_bid: object) -> None:
    """
    Test bar from dict roundtrip.
    """
    bar = Bar(
        audusd_1_min_bid,
        Price.from_str("1.00001"),
        Price.from_str("1.00010"),
        Price.from_str("1.00000"),
        Price.from_str("1.00002"),
        Quantity.from_int(100_000),
        1,
        2,
    )

    restored = Bar.from_dict(bar.to_dict())

    assert restored == bar


def test_bar_spec_pickle_roundtrip() -> None:
    """
    Test bar spec pickle roundtrip.
    """
    spec = BarSpecification(1, BarAggregation.MINUTE, PriceType.BID)
    restored = pickle.loads(pickle.dumps(spec))

    assert restored == spec
    assert restored.step == 1
    assert restored.aggregation == BarAggregation.MINUTE
    assert restored.price_type == PriceType.BID


@pytest.mark.parametrize(
    ("aggregation", "expected"),
    [
        (BarAggregation.MILLISECOND, True),
        (BarAggregation.SECOND, True),
        (BarAggregation.MINUTE, True),
        (BarAggregation.HOUR, True),
        (BarAggregation.DAY, True),
        (BarAggregation.WEEK, True),
        (BarAggregation.MONTH, True),
        (BarAggregation.TICK, False),
        (BarAggregation.VOLUME, False),
        (BarAggregation.VALUE, False),
        (BarAggregation.TICK_IMBALANCE, False),
        (BarAggregation.TICK_RUNS, False),
    ],
)
def test_bar_spec_is_time_aggregated(aggregation: object, expected: object) -> None:
    """
    Test bar spec is time aggregated.
    """
    spec = BarSpecification(1, aggregation, PriceType.LAST)
    assert spec.is_time_aggregated() == expected


@pytest.mark.parametrize(
    ("aggregation", "expected"),
    [
        (BarAggregation.TICK, True),
        (BarAggregation.TICK_IMBALANCE, True),
        (BarAggregation.VOLUME, True),
        (BarAggregation.VOLUME_IMBALANCE, True),
        (BarAggregation.VALUE, True),
        (BarAggregation.VALUE_IMBALANCE, True),
        (BarAggregation.MINUTE, False),
        (BarAggregation.TICK_RUNS, False),
    ],
)
def test_bar_spec_is_threshold_aggregated(aggregation: object, expected: object) -> None:
    """
    Test bar spec is threshold aggregated.
    """
    spec = BarSpecification(1, aggregation, PriceType.LAST)
    assert spec.is_threshold_aggregated() == expected


@pytest.mark.parametrize(
    ("aggregation", "expected"),
    [
        (BarAggregation.TICK_RUNS, True),
        (BarAggregation.VOLUME_RUNS, True),
        (BarAggregation.VALUE_RUNS, True),
        (BarAggregation.MINUTE, False),
        (BarAggregation.TICK, False),
        (BarAggregation.VOLUME, False),
        (BarAggregation.TICK_IMBALANCE, False),
    ],
)
def test_bar_spec_is_information_aggregated(aggregation: object, expected: object) -> None:
    """
    Test bar spec is information aggregated.
    """
    spec = BarSpecification(1, aggregation, PriceType.LAST)
    assert spec.is_information_aggregated() == expected


@pytest.mark.parametrize(
    ("step", "aggregation", "expected_ns"),
    [
        (500, BarAggregation.MILLISECOND, 500_000_000),
        (10, BarAggregation.SECOND, 10_000_000_000),
        (5, BarAggregation.MINUTE, 300_000_000_000),
        (1, BarAggregation.HOUR, 3_600_000_000_000),
        (1, BarAggregation.DAY, 86_400_000_000_000),
    ],
)
def test_bar_spec_get_interval_ns(step: object, aggregation: object, expected_ns: object) -> None:
    """
    Test bar spec get interval ns.
    """
    spec = BarSpecification(step, aggregation, PriceType.LAST)
    assert spec.get_interval_ns() == expected_ns


def test_bar_spec_from_timedelta() -> None:
    """
    Test bar spec from timedelta.
    """
    spec = BarSpecification.from_timedelta(timedelta(minutes=5), PriceType.MID)

    assert spec.step == 5
    assert spec.aggregation == BarAggregation.MINUTE
    assert spec.price_type == PriceType.MID


@pytest.mark.parametrize(
    ("duration", "expected_step", "expected_agg"),
    [
        (timedelta(milliseconds=250), 250, BarAggregation.MILLISECOND),
        (timedelta(seconds=30), 30, BarAggregation.SECOND),
        (timedelta(hours=4), 4, BarAggregation.HOUR),
        (timedelta(days=1), 1, BarAggregation.DAY),
    ],
)
def test_bar_spec_from_timedelta_various(
    duration: object,
    expected_step: object,
    expected_agg: object,
) -> None:
    """
    Test bar spec from timedelta various.
    """
    spec = BarSpecification.from_timedelta(duration, PriceType.LAST)

    assert spec.step == expected_step
    assert spec.aggregation == expected_agg


@pytest.mark.parametrize(
    ("aggregation", "expected"),
    [
        (BarAggregation.MILLISECOND, True),
        (BarAggregation.MINUTE, True),
        (BarAggregation.TICK, False),
        (BarAggregation.VOLUME, False),
    ],
)
def test_bar_spec_check_time_aggregated(aggregation: object, expected: object) -> None:
    """
    Test bar spec check time aggregated.
    """
    assert BarSpecification.check_time_aggregated(aggregation) == expected


@pytest.mark.parametrize(
    ("aggregation", "expected"),
    [
        (BarAggregation.TICK, True),
        (BarAggregation.VOLUME, True),
        (BarAggregation.VALUE, True),
        (BarAggregation.MINUTE, False),
    ],
)
def test_bar_spec_check_threshold_aggregated(aggregation: object, expected: object) -> None:
    """
    Test bar spec check threshold aggregated.
    """
    assert BarSpecification.check_threshold_aggregated(aggregation) == expected


@pytest.mark.parametrize(
    ("aggregation", "expected"),
    [
        (BarAggregation.TICK_RUNS, True),
        (BarAggregation.VOLUME_RUNS, True),
        (BarAggregation.VALUE_RUNS, True),
        (BarAggregation.TICK, False),
        (BarAggregation.MINUTE, False),
    ],
)
def test_bar_spec_check_information_aggregated(aggregation: object, expected: object) -> None:
    """
    Test bar spec check information aggregated.
    """
    assert BarSpecification.check_information_aggregated(aggregation) == expected


def test_bar_type_pickle_roundtrip(audusd_id: InstrumentId, one_min_bid: object) -> None:
    """
    Test bar type pickle roundtrip.
    """
    bar_type = BarType(audusd_id, one_min_bid)
    restored = pickle.loads(pickle.dumps(bar_type))

    assert restored == bar_type
    assert str(restored) == str(bar_type)
    assert restored.instrument_id == audusd_id
    assert restored.spec == one_min_bid


def test_bar_type_composite_pickle_roundtrip() -> None:
    """
    Test bar type composite pickle roundtrip.
    """
    bar_type = BarType.from_str(
        "BTCUSDT-PERP.BINANCE-2-MINUTE-LAST-INTERNAL@1-MINUTE-EXTERNAL",
    )
    restored = pickle.loads(pickle.dumps(bar_type))

    assert restored == bar_type
    assert restored.is_composite()
    assert str(restored) == str(bar_type)


def test_bar_type_is_standard(audusd_id: InstrumentId, one_min_bid: object) -> None:
    """
    Test bar type is standard.
    """
    bar_type = BarType(audusd_id, one_min_bid)
    assert bar_type.is_standard() is True
    assert bar_type.is_composite() is False


def test_bar_type_is_composite_from_str() -> None:
    """
    Test bar type is composite from str.
    """
    bar_type = BarType.from_str(
        "BTCUSDT-PERP.BINANCE-2-MINUTE-LAST-INTERNAL@1-MINUTE-EXTERNAL",
    )
    assert bar_type.is_composite() is True
    assert bar_type.is_standard() is False


def test_bar_type_is_externally_aggregated(audusd_id: InstrumentId, one_min_bid: object) -> None:
    """
    Test bar type is externally aggregated.
    """
    external = BarType(audusd_id, one_min_bid, AggregationSource.EXTERNAL)
    internal = BarType(audusd_id, one_min_bid, AggregationSource.INTERNAL)

    assert external.is_externally_aggregated() is True
    assert external.is_internally_aggregated() is False
    assert internal.is_internally_aggregated() is True
    assert internal.is_externally_aggregated() is False


def test_bar_type_standard_and_composite_accessors() -> None:
    """
    Test bar type standard and composite accessors.
    """
    bar_type = BarType.from_str(
        "BTCUSDT-PERP.BINANCE-2-MINUTE-LAST-INTERNAL@1-MINUTE-EXTERNAL",
    )
    std = bar_type.standard()
    comp = bar_type.composite()

    assert std.is_standard() is True
    assert std.spec.step == 2
    assert std.spec.aggregation == BarAggregation.MINUTE
    assert comp.is_standard() is True
    assert comp.spec.step == 1
    assert comp.spec.aggregation == BarAggregation.MINUTE
    assert comp.aggregation_source == AggregationSource.EXTERNAL


def test_bar_type_id_spec_key(audusd_id: InstrumentId, one_min_bid: object) -> None:
    """
    Test bar type id spec key.
    """
    bt_ext = BarType(audusd_id, one_min_bid, AggregationSource.EXTERNAL)
    bt_int = BarType(audusd_id, one_min_bid, AggregationSource.INTERNAL)

    key_ext = bt_ext.id_spec_key()
    key_int = bt_int.id_spec_key()

    assert key_ext == (audusd_id, one_min_bid)
    assert key_ext == key_int


def test_bar_type_new_composite(audusd_id: InstrumentId) -> None:
    """
    Test bar type new composite.
    """
    bar_type = BarType.new_composite(
        instrument_id=audusd_id,
        spec=BarSpecification(5, BarAggregation.MINUTE, PriceType.BID),
        aggregation_source=AggregationSource.INTERNAL,
        composite_step=1,
        composite_aggregation=BarAggregation.MINUTE,
        composite_aggregation_source=AggregationSource.EXTERNAL,
    )

    assert bar_type.is_composite() is True
    assert bar_type.standard().spec.step == 5
    assert bar_type.composite().spec.step == 1


def test_bar_pickle_roundtrip(audusd_1_min_bid: object) -> None:
    """
    Test bar pickle roundtrip.
    """
    bar = Bar(
        bar_type=audusd_1_min_bid,
        open=Price.from_str("1.00001"),
        high=Price.from_str("1.00010"),
        low=Price.from_str("1.00000"),
        close=Price.from_str("1.00002"),
        volume=Quantity.from_str("100000"),
        ts_event=1,
        ts_init=2,
    )

    restored = pickle.loads(pickle.dumps(bar))

    assert restored == bar
    assert restored.bar_type == bar.bar_type
    assert restored.open == bar.open
    assert restored.high == bar.high
    assert restored.low == bar.low
    assert restored.close == bar.close
    assert restored.volume == bar.volume
    assert restored.ts_event == 1
    assert restored.ts_init == 2


def test_bar_pickle_composite_bar_type() -> None:
    """
    Test bar pickle composite bar type.
    """
    bar_type = BarType.from_str(
        "BTCUSDT-PERP.BINANCE-2-MINUTE-LAST-INTERNAL@1-MINUTE-EXTERNAL",
    )

    bar = Bar(
        bar_type=bar_type,
        open=Price.from_str("50000.0"),
        high=Price.from_str("50100.0"),
        low=Price.from_str("49900.0"),
        close=Price.from_str("50050.0"),
        volume=Quantity.from_str("10.5"),
        ts_event=1_000_000_000,
        ts_init=1_000_000_001,
    )

    restored = pickle.loads(pickle.dumps(bar))

    assert restored == bar
    assert restored.bar_type.is_composite()
    assert str(restored.bar_type) == str(bar.bar_type)


@pytest.mark.parametrize(
    ("index", "value", "message"),
    [
        (2, 255, "`precision` exceeded maximum `WEI_PRECISION` (18), was 255"),
        (
            5,
            170_141_183_460_460_000_000_000_000_001,
            "raw value 170141183460460000000000000001 outside valid range "
            "[-170141183460460000000000000000, 170141183460460000000000000000]",
        ),
        (
            6,
            340_282_366_920_930_000_000_000_000_001,
            "raw value 340282366920930000000000000001 exceeds "
            "QUANTITY_RAW_MAX=340282366920930000000000000000",
        ),
        (7, 19, "`precision` exceeded maximum `WEI_PRECISION` (18), was 19"),
    ],
)
def test_bar_setstate_rejects_invalid_state_without_mutation(
    audusd_1_min_bid: object,
    index: int,
    value: object,
    message: str,
) -> None:
    """
    Test bar setstate rejects invalid state without mutation.
    """
    bar = Bar(
        bar_type=audusd_1_min_bid,
        open=Price.from_str("1.00001"),
        high=Price.from_str("1.00010"),
        low=Price.from_str("1.00000"),
        close=Price.from_str("1.00002"),
        volume=Quantity.from_int(100_000),
        ts_event=1,
        ts_init=2,
    )

    other = Bar(
        bar_type=BarType.from_str("USD/JPY.SIM-5-MINUTE-ASK-EXTERNAL"),
        open=Price.from_str("150.001"),
        high=Price.from_str("150.010"),
        low=Price.from_str("150.000"),
        close=Price.from_str("150.002"),
        volume=Quantity.from_int(7),
        ts_event=5,
        ts_init=6,
    )

    original_state = bar.__getstate__()
    state = list(other.__getstate__())
    state[index] = value

    with pytest.raises(ValueError, match=re.escape(message)) as exc_info:
        bar.__setstate__(tuple(state))

    assert str(exc_info.value) == message
    assert bar.__getstate__() == original_state


def test_bar_setstate_accepts_state_outside_ohlc_invariants(audusd_1_min_bid: object) -> None:
    """
    Test bar setstate accepts state outside OHLC invariants.
    """
    bar = Bar(
        bar_type=audusd_1_min_bid,
        open=Price.from_str("1.00001"),
        high=Price.from_str("1.00010"),
        low=Price.from_str("1.00000"),
        close=Price.from_str("1.00002"),
        volume=Quantity.from_int(100_000),
        ts_event=1,
        ts_init=2,
    )

    state = list(bar.__getstate__())
    state[3], state[4] = state[4], state[3]

    bar.__setstate__(tuple(state))
    restored = pickle.loads(pickle.dumps(bar))

    assert bar.__getstate__() == tuple(state)
    assert restored.__getstate__() == tuple(state)
    assert restored.high == Price.from_str("1.00000")
    assert restored.low == Price.from_str("1.00010")


def test_bar_rejects_mixed_price_precisions(audusd_1_min_bid: object) -> None:
    """
    Reject bars whose OHLC prices do not share the same precision.
    """
    with pytest.raises(ValueError, match="same precision"):
        Bar(
            bar_type=audusd_1_min_bid,
            open=Price.from_str("1.00001"),
            high=Price.from_str("1.0001"),
            low=Price.from_str("1.00000"),
            close=Price.from_str("1.00002"),
            volume=Quantity.from_int(100_000),
            ts_event=1,
            ts_init=2,
        )
