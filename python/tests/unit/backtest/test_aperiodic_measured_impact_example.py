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
Test the measured impact example on synthetic Aperiodic rows.
"""

import asyncio
import importlib.util
import json
from decimal import Decimal
from pathlib import Path
from types import ModuleType
from types import SimpleNamespace
from typing import NamedTuple

import pytest

from nautilus_trader.adapters.aperiodic import AperiodicDataset
from nautilus_trader.common import Clock
from nautilus_trader.common import OrderFactory
from nautilus_trader.model import AssetClass
from nautilus_trader.model import Currency
from nautilus_trader.model import CustomData
from nautilus_trader.model import OrderSide
from nautilus_trader.model import PerpetualContract
from nautilus_trader.model import Price
from nautilus_trader.model import Quantity
from nautilus_trader.model import StrategyId
from nautilus_trader.model import Symbol
from nautilus_trader.model import TraderId


HOUR = 3_600_000_000_000
FIRST_CLOSE = 1_782_867_600_000_000_000


@pytest.fixture(scope="module")
def example() -> ModuleType:
    """
    Load the example program.
    """
    path = (
        Path(__file__).resolve().parents[4]
        / "examples"
        / "backtest"
        / "aperiodic_measured_impact.py"
    )
    spec = importlib.util.spec_from_file_location("aperiodic_measured_impact_example", path)
    assert spec is not None
    assert spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


@pytest.fixture
def instrument(example: ModuleType) -> PerpetualContract:
    """
    Provide a contract whose price precision is finer than its tick.
    """
    usdt = Currency.from_str("USDT")

    return PerpetualContract(
        instrument_id=example.INSTRUMENT_ID,
        raw_symbol=Symbol("TSLAUSDT"),
        underlying="TSLA",
        asset_class=AssetClass.EQUITY,
        quote_currency=usdt,
        settlement_currency=usdt,
        is_inverse=False,
        price_precision=5,
        size_precision=2,
        price_increment=Price.from_str("0.01000"),
        size_increment=Quantity.from_str("0.01"),
        ts_event=0,
        ts_init=0,
    )


def hourly_rows(
    example: ModuleType,
    dataset: AperiodicDataset,
    **columns: list[str] | list[float] | list[None] | list[str | None],
) -> list[CustomData]:
    """
    Build one row per hour, with floats and decimals tagged as Aperiodic sends them.
    """
    data_type = example.hourly_series(dataset).data_type()
    rows = []

    for hour, values in enumerate(zip(*columns.values(), strict=True)):
        close = FIRST_CLOSE + hour * HOUR

        envelope = {
            "type": "AperiodicAggregate",
            "data_type": {
                "type_name": data_type.type_name,
                "metadata": data_type.metadata,
                "identifier": data_type.identifier,
            },
            "payload": {
                "instrument_id": str(example.INSTRUMENT_ID),
                "fields": {
                    name: None
                    if value is None
                    else {"Float" if isinstance(value, float) else "Decimal": value}
                    for name, value in zip(columns, values, strict=True)
                },
                "ts_open": close - HOUR,
                "ts_event": close,
                "ts_init": close,
                "source": "history",
            },
        }

        rows.append(CustomData.from_json_bytes(json.dumps(envelope).encode()))
    return rows


def four_hours(example: ModuleType, lambdas: list[float]) -> NamedTuple:
    """
    Build a history that signals a buy in the second hour and a sell in the third.
    """
    return example.History(
        l1_price=hourly_rows(
            example,
            AperiodicDataset.L1_PRICE,
            bid_price=["90", "100", "101", "110"],
            ask_price=["90.10", "100.10", "101.10", "110.10"],
            bid_amount=["1", "0", "1", "1"],
            ask_amount=["1", "1", "1", "1"],
        ),
        flow=hourly_rows(
            example,
            AperiodicDataset.FLOW,
            taker_buy_volume=["1", "2", "1", "1"],
            taker_sell_volume=["2", "1", "2", "2"],
        ),
        impact=hourly_rows(example, AperiodicDataset.IMPACT, kyle_like_lambda=lambdas),
        slippage=hourly_rows(
            example,
            AperiodicDataset.SLIPPAGE,
            slippage_bps_vwap=[9.0, 1.0, 5.0, 9.0],
        ),
        ohlcv=[],
    )


def test_run_fills_at_measured_impact(example: ModuleType, instrument: PerpetualContract) -> None:
    """
    Buy from a one-sided quote on measured impact, then sell on the slippage floor.
    """
    history = four_hours(example, [0.0005, 0.0001, 0.0000001, 0.0009])
    fill_model = example.ImpactFillModel(history.impact, history.slippage)

    pnl, fills = example.run(instrument, history, fill_model, Decimal(10_000))

    assert [
        (fill.order_side, fill.last_qty.as_decimal(), fill.last_px.as_decimal())
        for fill, _ in fills
    ] == [
        (OrderSide.BUY, Decimal("99.90"), Decimal("101.10")),
        (OrderSide.SELL, Decimal("99.90"), Decimal("100.94")),
    ]
    assert pnl == Decimal("-26.075898")
    assert round(example.beyond_touch_bps(fills), 4) == Decimal("52.7101")


def test_run_fills_residual_one_tick_worse_by_default(
    example: ModuleType,
    instrument: PerpetualContract,
) -> None:
    """
    Fill the quoted size at the touch and the rest one tick worse.
    """
    history = four_hours(example, [0.0005, 0.0001, 0.0000001, 0.0009])

    pnl, fills = example.run(instrument, history, example.DefaultFillModel(), Decimal(10_000))

    assert [
        (fill.order_side, fill.last_qty.as_decimal(), fill.last_px.as_decimal())
        for fill, _ in fills
    ] == [
        (OrderSide.BUY, Decimal(1), Decimal("100.10")),
        (OrderSide.BUY, Decimal("98.90"), Decimal("100.11")),
        (OrderSide.SELL, Decimal(1), Decimal(101)),
        (OrderSide.SELL, Decimal("98.90"), Decimal("100.99")),
    ]
    assert pnl == Decimal("77.887055")


def test_run_pnl_excludes_open_position(example: ModuleType, instrument: PerpetualContract) -> None:
    """
    Charge the entry fee, but no unrealized PnL, for an open position.
    """
    history = four_hours(example, [0.0005, 0.0001, 0.0000001, 0.0009])
    opened = example.History(*[rows[:2] for rows in history])
    fill_model = example.ImpactFillModel(opened.impact, opened.slippage)

    pnl, fills = example.run(instrument, opened, fill_model, Decimal(10_000))

    assert len(fills) == 1
    assert pnl == Decimal("-5.049945")


def test_run_raises_when_impact_exceeds_price(
    example: ModuleType,
    instrument: PerpetualContract,
) -> None:
    """
    Leave a sell with no positive price unfilled and report it.
    """
    history = four_hours(example, [0.0005, 0.0001, 0.02, 0.0009])
    fill_model = example.ImpactFillModel(history.impact, history.slippage)

    with pytest.raises(RuntimeError, match="1 orders did not fill"):
        example.run(instrument, history, fill_model, Decimal(10_000))


def test_impact_before_first_measurement_raises(example: ModuleType) -> None:
    """
    Reject an order that precedes every measurement instead of using a later one.
    """
    impact = hourly_rows(example, AperiodicDataset.IMPACT, kyle_like_lambda=[0.0001])
    slippage = hourly_rows(example, AperiodicDataset.SLIPPAGE, slippage_bps_vwap=[1.0])
    fill_model = example.ImpactFillModel(impact, slippage)

    with pytest.raises(ValueError, match="No measured impact at or before 2026-07-01T00:59:59"):
        fill_model.impact(FIRST_CLOSE - 1, Decimal(1))


def test_null_measurement_raises(example: ModuleType) -> None:
    """
    Name the field and hour that Aperiodic could not measure.
    """
    impact = hourly_rows(example, AperiodicDataset.IMPACT, kyle_like_lambda=[None])

    with pytest.raises(ValueError, match="No kyle_like_lambda for the hour to 2026-07-01T01:00:00"):
        example.ImpactFillModel(impact, [])


def test_run_rejects_null_flow(example: ModuleType, instrument: PerpetualContract) -> None:
    """
    Stop before the replay instead of dropping the trade that a null hides.
    """
    history = four_hours(example, [0.0005, 0.0001, 0.0000001, 0.0009])
    flow = hourly_rows(
        example,
        AperiodicDataset.FLOW,
        taker_buy_volume=["1", "2", "1", "1"],
        taker_sell_volume=["2", "1", None, "2"],
    )

    with pytest.raises(ValueError, match="No taker_sell_volume for the hour to 2026-07-01T03"):
        example.run(
            instrument,
            history._replace(flow=flow),
            example.DefaultFillModel(),
            Decimal(10_000),
        )


def test_impact_is_zero_when_measurements_are_negative(example: ModuleType) -> None:
    """
    Never fill better than the best quote.
    """
    impact = hourly_rows(example, AperiodicDataset.IMPACT, kyle_like_lambda=[-0.0001])
    slippage = hourly_rows(example, AperiodicDataset.SLIPPAGE, slippage_bps_vwap=[-1.0])
    fill_model = example.ImpactFillModel(impact, slippage)

    assert fill_model.impact(FIRST_CLOSE, Decimal(1)) == 0


def test_limit_order_uses_default_fill(example: ModuleType, instrument: PerpetualContract) -> None:
    """
    Leave limit orders to the engine, which would otherwise price them beyond the touch.
    """
    history = four_hours(example, [0.0005, 0.0001, 0.0000001, 0.0009])
    fill_model = example.ImpactFillModel(history.impact, history.slippage)
    clock = Clock.new_test()
    clock.set_time(FIRST_CLOSE)
    factory = OrderFactory(TraderId("TRADER-001"), StrategyId("S-001"), clock)
    bid, ask = Price.from_str("100.00000"), Price.from_str("100.10000")
    quantity = Quantity.from_str("1.00")
    limit = factory.limit(instrument.id, OrderSide.BUY, quantity, ask)
    market = factory.market(instrument.id, OrderSide.BUY, quantity)

    assert fill_model.get_orderbook_for_fill_simulation(instrument, limit, bid, ask) is None
    assert fill_model.get_orderbook_for_fill_simulation(instrument, market, bid, ask) is not None


def test_load_history_rejects_month_missing_from_every_dataset(
    example: ModuleType,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """
    Reject a gap that a comparison between datasets cannot see.
    """
    august = FIRST_CLOSE + 31 * 24 * HOUR

    class Loader:
        def __init__(self, _config: object) -> None:
            pass

        async def request_series(
            self,
            _series: object,
            start: int,
            end: int,
        ) -> list[SimpleNamespace]:
            closes = [] if start == august else range(start, end + HOUR, HOUR)
            return [SimpleNamespace(ts_event=close) for close in closes]

    monkeypatch.setattr(example, "AperiodicDataLoader", Loader)

    with pytest.raises(ValueError, match=r"Expected 2208 hours of l1_price .* received 1464"):
        asyncio.run(example.load_history("test-key"))
