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
Test backtest engine custom data behavior.
"""

import json
from collections.abc import Callable
from collections.abc import Generator
from contextlib import contextmanager
from datetime import UTC
from datetime import datetime
from decimal import Decimal
from functools import partial
from pathlib import Path

import pytest

from nautilus_trader.backtest import BacktestEngine
from nautilus_trader.backtest import BacktestEngineConfig
from nautilus_trader.backtest import SimulationModule
from nautilus_trader.backtest import SimulationModuleContext
from nautilus_trader.common import DataActor
from nautilus_trader.common import DataActorConfig
from nautilus_trader.common import GreeksCalculator
from nautilus_trader.common import Signal
from nautilus_trader.common import TimeEvent
from nautilus_trader.execution import MakerTakerFeeModel
from nautilus_trader.model import AccountType
from nautilus_trader.model import ActorId
from nautilus_trader.model import AssetClass
from nautilus_trader.model import BookType
from nautilus_trader.model import ClientOrderId
from nautilus_trader.model import Currency
from nautilus_trader.model import CustomData
from nautilus_trader.model import DataType
from nautilus_trader.model import Equity
from nautilus_trader.model import GreeksData
from nautilus_trader.model import InstrumentId
from nautilus_trader.model import Money
from nautilus_trader.model import NautilusDataType
from nautilus_trader.model import OmsType
from nautilus_trader.model import OptionContract
from nautilus_trader.model import OptionKind
from nautilus_trader.model import OrderAccepted
from nautilus_trader.model import OrderFilled
from nautilus_trader.model import OrderInitialized
from nautilus_trader.model import OrderSide
from nautilus_trader.model import OrderStatus
from nautilus_trader.model import OrderSubmitted
from nautilus_trader.model import PositionOpened
from nautilus_trader.model import Price
from nautilus_trader.model import Quantity
from nautilus_trader.model import QuoteTick
from nautilus_trader.model import StrategyId
from nautilus_trader.model import Symbol
from nautilus_trader.model import Venue
from nautilus_trader.model import YieldCurve
from nautilus_trader.model import custom_data_backend_kind
from nautilus_trader.model import register_custom_data_class
from nautilus_trader.persistence import ParquetDataCatalog
from nautilus_trader.persistence import RustTestCustomData
from nautilus_trader.trading import ExecutionAlgorithm
from nautilus_trader.trading import Strategy
from nautilus_trader.trading import StrategyConfig
from tests.providers import TestInstrumentProvider


class _CustomDataStrategy(Strategy):
    def on_start(self) -> None:
        """
        On start.
        """
        self.subscribe_data(self.data_type)

    def on_data(self, data: CustomData) -> None:
        """
        On data.
        """
        self.received.append(data)


class _YieldCurveStrategy(_CustomDataStrategy):
    def on_data(self, data: CustomData) -> None:
        """
        On data.
        """
        self.cache.add_yield_curve(data.data)
        super().on_data(data)


class _CustomDataForwardingStrategy(_CustomDataStrategy):
    def on_data(self, data: CustomData) -> None:
        super().on_data(data)
        self.publish_data(self.output_type, CustomData(self.output_type, data.data))


class _YieldCurveGreeksStrategy(_YieldCurveStrategy):
    def on_stop(self) -> None:
        """
        On stop.
        """
        calculator = GreeksCalculator(self.cache, self.clock)
        self.greeks = calculator.instrument_greeks(
            self.option_id,
            flat_interest_rate=0.0425,
            ts_event=self.valuation_ns,
        )


def test_catalog_custom_data_reaches_backtest_strategy(tmp_path: Path) -> None:
    """
    Test catalog custom data reaches backtest strategy.
    """
    register_custom_data_class(RustTestCustomData)
    catalog_path = tmp_path / "catalog"
    catalog_path.mkdir()
    catalog = ParquetDataCatalog(str(catalog_path))
    instrument_id = InstrumentId.from_str("CUSTOM.TEST")
    metadata = {"source": "python", "venue": "TEST"}
    data_type = DataType("RustTestCustomData", metadata, str(instrument_id))

    custom_data = [
        CustomData(
            data_type,
            RustTestCustomData(instrument_id, 1.25, True, 1, 1),
        ),
        CustomData(
            data_type,
            RustTestCustomData(instrument_id, 2.5, False, 2, 2),
        ),
    ]

    catalog.write_custom_data(custom_data)
    loaded = catalog.query_custom_data(
        NautilusDataType.Custom("RustTestCustomData"),
        identifiers=[str(instrument_id)],
    )

    assert [custom_data_backend_kind(item) for item in loaded] == ["native", "native"]
    assert [item.data_type.type_name for item in loaded] == ["RustTestCustomData"] * 2
    assert [item.data_type.metadata for item in loaded] == [metadata] * 2
    assert [item.data_type.identifier for item in loaded] == [str(instrument_id)] * 2
    assert [item.data.instrument_id for item in loaded] == [instrument_id] * 2
    assert [item.data.value for item in loaded] == [1.25, 2.5]
    assert [item.data.flag for item in loaded] == [True, False]
    assert [item.ts_event for item in loaded] == [1, 2]
    assert [item.ts_init for item in loaded] == [1, 2]

    encoded = loaded[0].to_json_bytes()
    envelope = json.loads(encoded)
    restored = CustomData.from_json_bytes(encoded)

    assert set(envelope) == {"type", "data_type", "payload"}
    assert envelope["payload"]["value"] == 1.25
    assert restored.data_type == loaded[0].data_type
    assert restored.data.instrument_id == instrument_id
    assert restored.data.value == 1.25
    assert restored.data.flag is True
    assert restored.ts_event == 1
    assert restored.ts_init == 1

    strategy = _CustomDataStrategy(
        StrategyConfig(
            strategy_id=StrategyId("CUSTOM-DATA-STRATEGY"),
            log_events=False,
            log_commands=False,
        ),
    )

    strategy.data_type = data_type
    strategy.received = []

    engine = BacktestEngine(
        BacktestEngineConfig(
            bypass_logging=True,
            run_analysis=False,
        ),
    )

    engine.add_strategy(strategy)

    try:
        engine.add_data(list(reversed(loaded)), validate=True, sort=True)
        engine.run()
        result = engine.get_result()

        assert result.iterations == 2
        assert engine.backtest_start == 1
        assert engine.backtest_end == 2
        assert [item.data.value for item in strategy.received] == [1.25, 2.5]
        assert [item.ts_init for item in strategy.received] == [1, 2]
        for cache in (engine.cache, strategy.cache):
            assert cache.custom_data(data_type) == loaded[1]
            assert cache.custom_data_at_index(data_type, 0) == loaded[1]
            assert cache.custom_data_at_index(data_type, 1) == loaded[0]
            assert cache.custom_data_at_index(data_type, 2) is None
            assert cache.custom_data_history(data_type) == [loaded[1], loaded[0]]

    finally:
        engine.dispose()


def test_catalog_yield_curves_replay_to_caching_strategy(tmp_path: Path) -> None:
    """
    Replay catalog yield curves in time order to a strategy that caches them.
    """
    catalog_path = tmp_path / "catalog"
    catalog_path.mkdir()
    catalog = ParquetDataCatalog(str(catalog_path))
    data_type = DataType("YieldCurve", {"curve_name": "USD"})
    catalog.write_custom_data(
        [
            CustomData(data_type, YieldCurve("USD", [0.0], [0.04], 2, 3)),
            CustomData(data_type, YieldCurve("USD", [0.0], [0.05], 1, 4)),
        ],
    )
    loaded = catalog.query_custom_data(NautilusDataType.Custom("YieldCurve"))

    strategy = _YieldCurveStrategy(
        StrategyConfig(
            strategy_id=StrategyId("YIELD-CURVE-STRATEGY"),
            log_events=False,
            log_commands=False,
        ),
    )

    strategy.data_type = data_type
    strategy.received = []

    engine = BacktestEngine(
        BacktestEngineConfig(
            bypass_logging=True,
            run_analysis=False,
        ),
    )

    engine.add_strategy(strategy)

    try:
        engine.add_data(list(reversed(loaded)), validate=True, sort=True)
        engine.run()

        assert [item.data_type for item in strategy.received] == [data_type] * 2
        assert [item.data.interest_rates for item in strategy.received] == [[0.04], [0.05]]
        assert [item.ts_event for item in strategy.received] == [2, 1]
        assert [item.ts_init for item in strategy.received] == [3, 4]
    finally:
        engine.dispose()


@pytest.mark.parametrize("kind", ["GreeksData", "PortfolioGreeks", "YieldCurve"])
def test_catalog_greeks_custom_data_replays_and_reaches_another_actor(
    tmp_path: Path,
    kind: str,
) -> None:
    """
    Replay native Greeks custom data in time order and forward it to another actor.
    """
    if kind == "YieldCurve":
        values = [
            YieldCurve("USD", [0.0], [0.04], 9, 11),
            YieldCurve("USD", [0.0], [0.05], 19, 23),
        ]
    else:
        values = [
            GreeksData.from_delta(InstrumentId.from_str("ES.GLBX"), 1.25, 8.0, 11),
            GreeksData.from_delta(InstrumentId.from_str("ES.GLBX"), 2.5, 8.0, 23),
        ]

        if kind == "PortfolioGreeks":
            values = [value.to_portfolio_greeks() for value in values]

    data_type = DataType(kind, {"source": "catalog"}, "GREEKS-INPUT")
    output_type = DataType(kind, {"source": "actor"}, "GREEKS-OUTPUT")
    originals = [CustomData(data_type, value) for value in values]
    expected_payloads = [json.loads(item.to_json_bytes())["payload"] for item in originals]
    catalog_path = tmp_path / "catalog"
    catalog_path.mkdir()
    catalog = ParquetDataCatalog(str(catalog_path))
    catalog.write_custom_data(originals)
    loaded = catalog.query_custom_data(NautilusDataType.Custom(kind))
    sender = _CustomDataForwardingStrategy(StrategyConfig(strategy_id=StrategyId("SENDER-001")))
    sender.data_type = data_type
    sender.output_type = output_type
    sender.received = []
    receiver = _CustomDataStrategy(StrategyConfig(strategy_id=StrategyId("RECEIVER-002")))
    receiver.data_type = output_type
    receiver.received = []
    engine = BacktestEngine(BacktestEngineConfig(bypass_logging=True, run_analysis=False))
    engine.add_strategy(sender)
    engine.add_strategy(receiver)

    try:
        engine.add_data(list(reversed(loaded)), validate=True, sort=True)
        engine.run()

        assert engine.get_result().iterations == 2

        for actor, expected_type in ((sender, data_type), (receiver, output_type)):
            assert [item.data_type for item in actor.received] == [expected_type] * 2
            assert [custom_data_backend_kind(item) for item in actor.received] == ["native"] * 2
            assert [type(item.data).__name__ for item in actor.received] == [kind] * 2
            assert [item.ts_init for item in actor.received] == [11, 23]
            assert [
                json.loads(item.to_json_bytes())["payload"] for item in actor.received
            ] == expected_payloads
    finally:
        engine.dispose()


@pytest.mark.parametrize("resume", [False, True], ids=["end", "next_batch"])
def test_signal_published_between_streaming_batches_delivers_before_return(
    queued_signal_backtest: tuple[BacktestEngine, InstrumentId],
    resume: bool,
) -> None:
    """
    Deliver inline during each pause and queue callbacks during replay and finalization.
    """
    engine, instrument_id = queued_signal_backtest
    trace = []

    class Recorder(DataActor):
        def on_start(self) -> None:
            self.subscribe_signal("between")
            self.subscribe_quotes(instrument_id)
            self.clock.set_time_alert_ns("tail", 5)

        def on_quote(self, quote: QuoteTick) -> None:
            self.publish_signal("between", str(quote.ts_init))
            trace.append("quote returned")

        def on_time_event(self, event: TimeEvent) -> None:
            self.publish_signal("between", event.name)
            trace.append("timer returned")

        def on_signal(self, signal: Signal) -> None:
            trace.append(signal.value)

    actor = Recorder()
    engine.add_actor(actor)
    engine.run(end=5, streaming=True)
    actor.publish_signal("between", "first pause")
    trace.append("publish returned")
    expected = ["quote returned", "1", "first pause", "publish returned"]
    assert trace == expected

    if resume:
        engine.clear_data()

        tick = QuoteTick(
            instrument_id,
            Price.from_str("0.70001"),
            Price.from_str("0.70010"),
            Quantity.from_int(1),
            Quantity.from_int(1),
            3,
            3,
        )

        engine.add_data([tick])
        engine.run(end=5, streaming=True)
        actor.publish_signal("between", "second pause")
        trace.append("publish returned")
        expected.extend(["quote returned", "3", "second pause", "publish returned"])
        assert trace == expected

    engine.end()
    assert trace == [*expected, "timer returned", "tail"]


def test_failed_replay_row_delivers_admitted_signal_before_return(
    queued_signal_backtest: tuple[BacktestEngine, InstrumentId],
) -> None:
    """
    Deliver the pre-process signal before the host observes the missing instrument.
    """
    engine, _ = queued_signal_backtest
    trace = []

    class Recorder(DataActor):
        def on_start(self) -> None:
            self.subscribe_signal("row")

        def on_signal(self, signal: Signal) -> None:
            trace.append(signal.value)

    actor = Recorder()

    class Publisher(SimulationModule):
        def pre_process(self, _data: QuoteTick) -> None:
            actor.publish_signal("row", "before error")
            trace.append("publish returned")

        def process(self, _ts_now: int, _context: SimulationModuleContext) -> None:
            pass

    engine.add_actor(actor)
    _add_module_venue(engine, Publisher())

    missing = QuoteTick(
        InstrumentId.from_str("MISSING.OTHER"),
        Price.from_str("1"),
        Price.from_str("2"),
        Quantity.from_int(1),
        Quantity.from_int(1),
        3,
        3,
    )

    engine.add_data([missing], validate=False)

    with pytest.raises(
        RuntimeError,
        match=r"No matching engine found for instrument MISSING\.OTHER",
    ):
        engine.run(streaming=True)

    assert trace == ["publish returned", "before error"]
    actor.publish_signal("row", "after error")
    engine.end()
    assert trace == ["publish returned", "before error", "after error"]


@pytest.mark.parametrize("streaming", [False, True], ids=["run", "end"])
def test_strategy_on_stop_error_propagates_after_finalization(
    queued_signal_backtest: tuple[BacktestEngine, InstrumentId],
    streaming: bool,
) -> None:
    """
    Settle the closing order before reporting the strategy's stop error.
    """
    engine, instrument_id = queued_signal_backtest

    class FailingStrategy(Strategy):
        def on_start(self) -> None:
            self.subscribe_quotes(instrument_id)

        def on_quote(self, _quote: QuoteTick) -> None:
            order = self.order_factory.market(
                instrument_id=instrument_id,
                order_side=OrderSide.BUY,
                quantity=Quantity.from_int(2_000),
            )
            self.submit_order(order)

        def on_stop(self) -> None:
            self.close_all_positions(instrument_id)
            raise ValueError("journal write failed")

    engine.add_strategy(FailingStrategy())
    if streaming:
        engine.run(streaming=True)
        assert engine.run_finished is None

    finalize = engine.end if streaming else engine.run
    with pytest.raises(RuntimeError, match="Python on_stop failed") as exc_info:
        finalize()

    assert "ValueError: journal write failed" in str(exc_info.value)
    assert engine.cache.positions_open() == []
    assert len(engine.cache.positions_closed()) == 1
    assert engine.iteration == 1
    assert engine.run_finished is not None
    assert engine.backtest_end == 1


@pytest.mark.parametrize("entry_point", ["run", "end", "streaming_run", "streaming_replay_error"])
def test_managed_strategy_on_stop_error_propagates_after_finalization(
    queued_signal_backtest: tuple[BacktestEngine, InstrumentId],
    entry_point: str,
) -> None:
    """
    Report a stop hook failure when the market exit timer completes a pending stop.
    """
    engine, instrument_id = queued_signal_backtest
    exit_time = 1_000_001

    class FailingStrategy(Strategy):
        def on_start(self) -> None:
            self.subscribe_quotes(instrument_id)

        def on_quote(self, _quote: QuoteTick) -> None:
            order = self.order_factory.market(
                instrument_id=instrument_id,
                order_side=OrderSide.BUY,
                quantity=Quantity.from_int(2_000),
            )
            self.submit_order(order)

        def on_position_opened(self, _event: PositionOpened) -> None:
            self.stop()

        def on_stop(self) -> None:
            raise ValueError("managed journal write failed")

    strategy = FailingStrategy(StrategyConfig(manage_stop=True, market_exit_interval_ms=1))
    engine.add_strategy(strategy)

    streaming = entry_point.startswith("streaming_")
    replay_error = entry_point == "streaming_replay_error"
    end_time = exit_time
    if streaming:
        end_time += 1
        last_instrument_id = InstrumentId.from_str("MISSING.SIM") if replay_error else instrument_id
        engine.add_data(
            [
                QuoteTick(
                    last_instrument_id,
                    Price.from_str("0.70001"),
                    Price.from_str("0.70010"),
                    Quantity.from_int(2_000),
                    Quantity.from_int(2_000),
                    end_time,
                    end_time,
                ),
            ],
            validate=not replay_error,
        )
    elif entry_point == "end":
        engine.run(end=exit_time, streaming=True)
        assert strategy.is_exiting()
        assert engine.run_finished is None

    finalize = (
        engine.end
        if entry_point == "end"
        else partial(engine.run, end=end_time, streaming=streaming)
    )
    with pytest.raises(RuntimeError, match="ValueError: managed journal write failed") as exc_info:
        finalize()

    if replay_error:
        assert str(exc_info.value).startswith("No matching engine found for instrument MISSING.SIM")

    assert engine.cache.positions_open() == []
    assert len(engine.cache.positions_closed()) == 1
    assert strategy.clock.timer_names() == []
    assert engine.iteration == (2 if entry_point == "streaming_run" else 1)
    assert engine.run_finished is not None
    assert engine.backtest_end == end_time


def test_end_completes_managed_stop_before_diagnostics(
    queued_signal_backtest: tuple[BacktestEngine, InstrumentId],
) -> None:
    """
    Deliver signals during the managed exit and skip them after the strategy stops.
    """
    engine, _ = queued_signal_backtest
    trace = []

    class Recorder(Strategy):
        def on_start(self) -> None:
            self.subscribe_signal("diagnostics")

        def on_market_exit(self) -> None:
            self.publish_signal("diagnostics", "exiting")
            trace.append("exit published")

        def on_stop(self) -> None:
            trace.append("stopped")

        def on_signal(self, signal: Signal) -> None:
            trace.append(signal.value)

    strategy = Recorder(StrategyConfig(manage_stop=True))

    class Publisher(SimulationModule):
        def process(self, _ts_now: int, _context: SimulationModuleContext) -> None:
            pass

        def log_diagnostics(self) -> None:
            strategy.publish_signal("diagnostics", "after stop")
            trace.append("publish returned")

    _add_module_venue(engine, Publisher())
    engine.add_strategy(strategy)
    engine.run(streaming=True)
    engine.end()

    assert strategy.is_stopped()
    assert trace == ["exit published", "exiting", "stopped", "publish returned"]


def _add_module_venue(engine: BacktestEngine, module: SimulationModule) -> None:
    engine.add_venue(
        venue=Venue("OTHER"),
        oms_type=OmsType.NETTING,
        account_type=AccountType.MARGIN,
        starting_balances=[Money.from_str("1000 USD")],
        fee_model=MakerTakerFeeModel(maker_rate=Decimal(0), taker_rate=Decimal(0)),
        modules=[module],
    )


@pytest.fixture
def queued_signal_backtest() -> Generator[tuple[BacktestEngine, InstrumentId]]:
    """
    Provide a backtest with one quote ready for replay.
    """
    instrument = TestInstrumentProvider.audusd_sim()
    instrument_id = instrument.id
    engine = BacktestEngine(BacktestEngineConfig(bypass_logging=True, run_analysis=False))
    engine.add_venue(
        venue=instrument_id.venue,
        oms_type=OmsType.NETTING,
        account_type=AccountType.MARGIN,
        base_currency=Currency.from_str("USD"),
        starting_balances=[Money.from_str("1_000_000 USD")],
        fee_model=MakerTakerFeeModel(maker_rate=Decimal(0), taker_rate=Decimal(0)),
    )
    engine.add_instrument(instrument)
    engine.add_data(
        [
            QuoteTick(
                instrument_id,
                Price.from_str("0.70000"),
                Price.from_str("0.70010"),
                Quantity.from_int(2_000),
                Quantity.from_int(2_000),
                1,
                1,
            ),
        ],
    )

    try:
        yield engine, instrument_id
    finally:
        engine.dispose()


def test_nested_signal_settles_before_book_subscription(
    queued_signal_backtest: tuple[BacktestEngine, InstrumentId],
) -> None:
    """
    Deliver the pending sibling and nested signal before creating the managed book.
    """
    engine, instrument_id = queued_signal_backtest
    first = ActorId("FIRST")
    second = ActorId("SECOND")
    trace = []

    class NestedSignalActor(DataActor):
        label: ActorId

        def on_start(self) -> None:
            with self.hook("start"):
                self.subscribe_signal("a", priority=100 if self.actor_id == first else 10)
                if self.actor_id == first:
                    self.subscribe_signal("ready")
                else:
                    self.publish_signal("ready", "startup")

        def on_quote(self, quote: QuoteTick) -> None:
            with self.hook("quote"):
                self.subscribe_signal("b")
                self.publish_signal("a", "outer", ts_event=quote.ts_event)

        def on_signal(self, signal: Signal) -> None:
            with self.hook(signal.name):
                self.unsubscribe_signal(signal.name)
                if signal.name == "ready":
                    self.subscribe_quotes(instrument_id)
                elif self.actor_id == first and signal.name == "a":
                    self.publish_signal("b", "nested", ts_event=signal.ts_event)
                    self.subscribe_book_deltas(instrument_id, BookType.L2_MBP, managed=True)

        @contextmanager
        def hook(self, event: str) -> Generator[None]:
            # Hook exceptions can be logged, so record entry before touching the facade
            trace.append((self.label, event))
            assert not self.cache.has_order_book(instrument_id)
            yield
            trace.append((self.actor_id, "returned"))

    for actor_id in (first, second):
        actor = NestedSignalActor(DataActorConfig(actor_id=actor_id))
        actor.label = actor_id
        engine.add_actor(actor)

    engine.run(streaming=True)

    expected = [
        (first, "start"),
        (second, "start"),
        (first, "ready"),
        (first, "quote"),
        (first, "a"),
        (second, "a"),
        (first, "b"),
    ]

    assert trace == [
        (actor_id, marker) for actor_id, event in expected for marker in (event, "returned")
    ]
    book = engine.cache.order_book(instrument_id)
    assert book is not None
    assert (book.instrument_id, book.book_type) == (instrument_id, BookType.L2_MBP)
    engine.end()


def test_raw_subscriber_nested_signal_waits_for_pending_outer_recipient(
    queued_signal_backtest: tuple[BacktestEngine, InstrumentId],
) -> None:
    """
    A raw subscriber runs inline while its nested signal waits for the outer fan-out.
    """
    engine, instrument_id = queued_signal_backtest
    message = {"sequence": 7}
    trace = []

    class Publisher(DataActor):
        def on_start(self) -> None:
            self.subscribe_quotes(instrument_id)
            self.subscribe_signal("outer", priority=100)

        def on_quote(self, quote: QuoteTick) -> None:
            self.publish_signal("outer", "start", ts_event=quote.ts_event)

        def on_signal(self, signal: Signal) -> None:
            trace.append(("publisher", signal.name))
            self.publish_message("app.nested", message)
            trace.append(("publisher", "returned"))

    class Subscriber(DataActor):
        def on_start(self) -> None:
            self.subscribe_signal("outer", priority=10)
            self.subscribe_signal("nested")
            self.subscribe_topic("app.nested", self.on_message)

        def on_message(self, payload: object) -> None:
            trace.append(("raw", payload))
            self.publish_signal("nested", "from raw")
            trace.append(("raw", "returned"))

        def on_signal(self, signal: Signal) -> None:
            trace.append(("subscriber", signal.name))

    engine.add_actor(Subscriber())
    engine.add_actor(Publisher())
    engine.run(streaming=True)
    engine.end()

    assert trace == [
        ("publisher", "outer"),
        ("raw", message),
        ("raw", "returned"),
        ("publisher", "returned"),
        ("subscriber", "outer"),
        ("subscriber", "nested"),
    ]
    assert trace[1][1] is message


def test_position_opened_precedes_signal_published_by_fill_hook(
    queued_signal_backtest: tuple[BacktestEngine, InstrumentId],
) -> None:
    """
    The fill hook sees the open position before its queued notification arrives.
    """
    engine, instrument_id = queued_signal_backtest
    order_id = ClientOrderId("BUY-1")
    quantity = Quantity.from_int(2_000)
    trace = []

    class FillStrategy(Strategy):
        def on_start(self) -> None:
            self.subscribe_quotes(instrument_id)
            self.subscribe_signal("fill")

        def on_quote(self, quote: QuoteTick) -> None:
            order = self.order_factory.market(
                quote.instrument_id,
                OrderSide.BUY,
                quantity,
                client_order_id=order_id,
            )
            self.submit_order(order)

        def on_order_filled(self, event: OrderFilled) -> None:
            positions = self.cache.positions_open(instrument_id=event.instrument_id)
            trace.append(("fill", event.client_order_id, [p.quantity for p in positions]))
            self.publish_signal("fill", str(event.client_order_id))
            trace.append(("fill returned", event.client_order_id))

        def on_position_opened(self, event: PositionOpened) -> None:
            trace.append(("opened", event.opening_order_id, event.quantity))

        def on_signal(self, signal: Signal) -> None:
            trace.append(("signal", signal.value))

    engine.add_strategy(FillStrategy())
    engine.run(streaming=True)

    assert trace == [
        ("fill", order_id, [quantity]),
        ("fill returned", order_id),
        ("opened", order_id, quantity),
        ("signal", str(order_id)),
    ]
    engine.end()


class _OrderLifecycleStrategy(Strategy):
    def on_start(self) -> None:
        self.subscribe_quotes(self.instrument_id)
        self.subscribe_signal("lifecycle", priority=100)
        self.clock.set_time_alert_ns("alert", 1)

    def on_quote(self, quote: QuoteTick) -> None:
        self.record(f"on_quote {quote.bid_price}")

        if self.cache.order(self.order_id) is None:
            order = self.order_factory.limit(
                self.instrument_id,
                OrderSide.BUY,
                Quantity.from_int(2_000),
                quote.ask_price,
                client_order_id=self.order_id,
            )
            self.submit_order(order)
            self.record("submit_order returned")

    def on_order_initialized(self, _event: OrderInitialized) -> None:
        self.record("on_order_initialized")

    def on_order_submitted(self, _event: OrderSubmitted) -> None:
        self.record("on_order_submitted")

    def on_order_accepted(self, _event: OrderAccepted) -> None:
        self.record("on_order_accepted")

    def on_order_filled(self, event: OrderFilled) -> None:
        self.record("on_order_filled")
        self.publish_signal("lifecycle", "filled", ts_event=event.ts_event)
        self.record("on_order_filled returned")

    def on_order_event(self, event: object) -> None:
        self.record(f"on_order_event {type(event).__name__}")

    def on_position_opened(self, _event: PositionOpened) -> None:
        self.record("on_position_opened")

    def on_time_event(self, event: TimeEvent) -> None:
        self.record(f"on_time_event {event.name}")

    def on_signal(self, signal: Signal) -> None:
        self.record(f"on_signal {signal.value}")
        if signal.value == "filled":
            self.publish_signal("lifecycle", "acknowledged", ts_event=signal.ts_event)
            self.record("on_signal returned")

    def record(self, hook: str) -> None:
        order = self.cache.order(self.order_id)
        status = None if order is None else order.status
        open_count = self.cache.positions_open_count(instrument_id=self.instrument_id)
        self.trace.append((f"strategy {hook}", self.clock.timestamp_ns(), status, open_count))


# Receives each lifecycle signal after the strategy, which subscribes with a higher priority
class _OrderLifecycleObserver(DataActor):
    def on_start(self) -> None:
        self.subscribe_signal("lifecycle", priority=10)

    def on_signal(self, signal: Signal) -> None:
        open_count = self.cache.positions_open_count(instrument_id=self.instrument_id)
        hook = f"observer on_signal {signal.value}"
        self.trace.append((hook, self.clock.timestamp_ns(), None, open_count))


def test_order_lifecycle_hooks_follow_publication_order(
    queued_signal_backtest: tuple[BacktestEngine, InstrumentId],
) -> None:
    """
    Order hooks, signals, and a timer follow publication order over settled state.
    """
    engine, instrument_id = queued_signal_backtest
    trace = []
    observer = _OrderLifecycleObserver()
    strategy = _OrderLifecycleStrategy()
    strategy.order_id = ClientOrderId("BUY-1")

    for component in (observer, strategy):
        component.instrument_id = instrument_id
        component.trace = trace

    engine.add_actor(observer)
    engine.add_strategy(strategy)
    engine.add_data(
        [
            QuoteTick(
                instrument_id,
                Price.from_str("0.70005"),
                Price.from_str("0.70015"),
                Quantity.from_int(2_000),
                Quantity.from_int(2_000),
                2,
                2,
            ),
        ],
    )
    engine.run(streaming=True)
    engine.end()

    initialized = OrderStatus.INITIALIZED
    submitted = OrderStatus.SUBMITTED
    filled = OrderStatus.FILLED
    assert trace == [
        ("strategy on_quote 0.70000", 1, None, 0),
        ("strategy submit_order returned", 1, initialized, 0),
        ("strategy on_order_initialized", 1, initialized, 0),
        ("strategy on_order_event OrderInitialized", 1, initialized, 0),
        ("strategy on_order_submitted", 1, submitted, 0),
        ("strategy on_order_event OrderSubmitted", 1, submitted, 0),
        ("strategy on_order_accepted", 1, filled, 1),
        ("strategy on_order_event OrderAccepted", 1, filled, 1),
        ("strategy on_order_filled", 1, filled, 1),
        ("strategy on_order_filled returned", 1, filled, 1),
        ("strategy on_order_event OrderFilled", 1, filled, 1),
        ("strategy on_position_opened", 1, filled, 1),
        ("strategy on_signal filled", 1, filled, 1),
        ("strategy on_signal returned", 1, filled, 1),
        ("observer on_signal filled", 1, None, 1),
        ("strategy on_signal acknowledged", 1, filled, 1),
        ("observer on_signal acknowledged", 1, None, 1),
        ("strategy on_time_event alert", 1, filled, 1),
        ("strategy on_quote 0.70005", 2, filled, 1),
    ]


def test_same_timestamp_timers_settle_queued_signals(
    queued_signal_backtest: tuple[BacktestEngine, InstrumentId],
) -> None:
    """
    Settle signals across drain passes before the next same-timestamp timer.
    """
    engine, instrument_id = queued_signal_backtest
    # One more signal than the backtest callback drain budget
    signal_count = 1025
    trace = []

    class TimerSignalActor(DataActor):
        def on_start(self) -> None:
            self.subscribe_quotes(instrument_id)
            self.subscribe_signal("timer")

            for name in ("b_observe", "a_publish"):
                self.clock.set_time_alert_ns(name, 2)

        def on_quote(self, quote: QuoteTick) -> None:
            self.record(str(quote.bid_price))

        def on_time_event(self, event: TimeEvent) -> None:
            self.record(event.name)
            if event.name == "a_publish":
                for i in range(1, signal_count + 1):
                    self.publish_signal("timer", str(i), ts_event=event.ts_event)
                self.record("published")

        def on_signal(self, signal: Signal) -> None:
            self.record(signal.value)
            if int(signal.value) == signal_count:
                self.subscribe_book_deltas(instrument_id, BookType.L2_MBP, managed=True)

        def record(self, name: str) -> None:
            trace.append(
                (name, self.clock.timestamp_ns(), self.cache.has_order_book(instrument_id)),
            )

    engine.add_actor(TimerSignalActor())
    engine.add_data(
        [
            QuoteTick(
                instrument_id,
                Price.from_str(bid),
                Price.from_str("0.70010"),
                Quantity.from_int(1),
                Quantity.from_int(1),
                ts,
                ts,
            )
            for bid, ts in [("0.70001", 2), ("0.70002", 2), ("0.70003", 3)]
        ],
    )
    engine.run(streaming=True)
    engine.end()

    expected = [
        ("0.70000", 1, False),
        ("0.70001", 2, False),
        ("0.70002", 2, False),
        ("a_publish", 2, False),
        ("published", 2, False),
    ]

    expected.extend((str(i), 2, False) for i in range(1, signal_count + 1))
    expected.extend([("b_observe", 2, True), ("0.70003", 3, True)])
    assert trace == expected


def test_explicit_timer_callback_runs_between_settled_callbacks(
    queued_signal_backtest: tuple[BacktestEngine, InstrumentId],
) -> None:
    """
    Run an explicit timer callback after pending callbacks and settle what it publishes.
    """
    engine, instrument_id = queued_signal_backtest
    trace = []

    class ExplicitTimerActor(DataActor):
        def on_start(self) -> None:
            self.subscribe_signal("timer")
            self.clock.set_time_alert_ns("c_observe", 2)
            self.clock.set_time_alert_ns("b_explicit", 2, callback=self.on_explicit)
            self.clock.set_time_alert_ns("a_publish", 2)

        def on_time_event(self, event: TimeEvent) -> None:
            self.record(event.name)
            if event.name == "a_publish":
                self.publish_signal("timer", "1", ts_event=event.ts_event)
                self.record("published")

        def on_explicit(self, event: TimeEvent) -> None:
            self.record(f"explicit {event.name}")
            self.publish_signal("timer", "2", ts_event=event.ts_event)
            self.record("explicit returned")

        def on_signal(self, signal: Signal) -> None:
            self.record(signal.value)

        def record(self, name: str) -> None:
            trace.append((name, self.clock.timestamp_ns(), self.cache.quote(instrument_id).ts_init))

    engine.add_actor(ExplicitTimerActor())
    engine.add_data(
        [
            QuoteTick(
                instrument_id,
                Price.from_str("0.70001"),
                Price.from_str("0.70010"),
                Quantity.from_int(1),
                Quantity.from_int(1),
                3,
                3,
            ),
        ],
    )
    engine.run(streaming=True)
    engine.end()

    assert trace == [
        ("a_publish", 2, 1),
        ("published", 2, 1),
        ("1", 2, 1),
        ("explicit b_explicit", 2, 1),
        ("explicit returned", 2, 1),
        ("2", 2, 1),
        ("c_observe", 2, 1),
    ]


@pytest.mark.parametrize("action", ["degrade_resume", "managed_stop", "resume_during_lookup"])
def test_managed_stop_survives_post_market_exit(
    queued_signal_backtest: tuple[BacktestEngine, InstrumentId],
    action: str,
) -> None:
    """
    Apply the original stop after the hook resumes the strategy or starts another exit.
    """
    engine, instrument_id = queued_signal_backtest
    trace = []
    restart_exit = action == "managed_stop"

    class ExitStrategy(Strategy):
        def on_start(self) -> None:
            self.subscribe_quotes(instrument_id)

        def on_quote(self, quote: QuoteTick) -> None:
            trace.append(("quote", quote.ts_event))
            self.stop()

        def on_market_exit(self) -> None:
            trace.append(("exit", self.is_exiting()))

        def __getattribute__(self, name: str) -> object:
            hook = super().__getattribute__(name)
            if name == "post_market_exit" and action == "resume_during_lookup":
                self.degrade()
                self.resume()
                trace.append(("resumed during lookup", self.is_running()))
            return hook

        def post_market_exit(self) -> None:
            trace.append(("post", self.is_exiting()))

            if restart_exit:
                self.stop()
            else:
                self.degrade()
                trace.append(("degraded", self.is_degraded()))
                self.resume()
            trace.append(("returned", self.is_running()))

        def on_stop(self) -> None:
            trace.append(("stop", self.is_exiting()))

    strategy = ExitStrategy(StrategyConfig(manage_stop=True, market_exit_interval_ms=1))
    engine.add_strategy(strategy)
    engine.add_data(
        [
            QuoteTick(
                instrument_id,
                Price.from_str("0.70001"),
                Price.from_str("0.70010"),
                Quantity.from_int(1),
                Quantity.from_int(1),
                1_000_002,
                1_000_002,
            ),
        ],
    )
    engine.run(streaming=True)

    post_events = (
        [("resumed during lookup", True)]
        if action == "resume_during_lookup"
        else [
            ("post", False),
            ("exit", True) if restart_exit else ("degraded", True),
            ("returned", True),
        ]
    )
    assert trace == [
        ("quote", 1),
        ("exit", True),
        *post_events,
        ("stop", restart_exit),
    ]
    assert strategy.is_stopped()
    assert strategy.is_exiting() == restart_exit
    assert strategy.clock.timer_names() == (
        [f"MARKET_EXIT_CHECK:{strategy.strategy_id}"] if restart_exit else []
    )
    engine.end()


@pytest.mark.parametrize("resume", [False, True], ids=["stop", "stop_resume"])
@pytest.mark.parametrize(
    ("backend", "register"),
    [
        (DataActor, BacktestEngine.add_actor),
        (Strategy, BacktestEngine.add_strategy),
        (ExecutionAlgorithm, BacktestEngine.add_exec_algorithm),
    ],
    ids=["actor", "strategy", "algorithm"],
)
def test_signal_lookup_invalidates_pending_hook(
    queued_signal_backtest: tuple[BacktestEngine, InstrumentId],
    backend: type,
    register: Callable[[BacktestEngine, object], None],
    resume: bool,
) -> None:
    """
    A lifecycle transition during hook lookup invalidates the pending signal.
    """
    engine, instrument_id = queued_signal_backtest
    trace = []

    class Publisher(DataActor):
        def on_start(self) -> None:
            self.subscribe_quotes(instrument_id)

        def on_quote(self, quote: QuoteTick) -> None:
            self.publish_signal("lookup", "old", ts_event=quote.ts_event)

    class Recipient(backend):  # ty: ignore[unsupported-base]
        def on_start(self) -> None:
            self.subscribe_signal("lookup")

        def __getattribute__(self, name: str) -> object:
            method = super().__getattribute__(name)
            if name == "on_signal" and not trace:
                self.stop()
                trace.append(("stopped", self.is_stopped()))

                if resume:
                    self.resume()
                    self.subscribe_signal("lookup")
                    trace.append(("resumed", self.is_running()))
                    self.publish_signal("lookup", "fresh")
            return method

        def on_signal(self, signal: Signal) -> None:
            trace.append((signal.value, self.is_running()))

    engine.add_actor(Publisher())
    register(engine, Recipient())
    engine.run(streaming=True)

    expected = [("stopped", True)]
    if resume:
        expected.extend([("resumed", True), ("fresh", True)])
    assert trace == expected
    engine.end()


def test_cached_yield_curve_sets_calculator_interest_rate() -> None:
    """
    Use a yield curve a strategy caches in place of the flat interest rate.
    """
    now_ns = int(datetime(2025, 3, 8, 12, tzinfo=UTC).timestamp() * 1_000_000_000)
    expiration_ns = int(datetime(2025, 4, 7, 12, tzinfo=UTC).timestamp() * 1_000_000_000)
    usd = Currency.from_str("USD")

    underlying = Equity(
        instrument_id=InstrumentId.from_str("AAPL.OPRA"),
        raw_symbol=Symbol("AAPL"),
        isin="US0378331005",
        currency=usd,
        price_precision=2,
        price_increment=Price.from_str("0.01"),
        lot_size=Quantity.from_int(1),
        ts_event=0,
        ts_init=0,
    )

    option = OptionContract(
        instrument_id=InstrumentId.from_str("AAPL250407C00149000.OPRA"),
        raw_symbol=Symbol("AAPL250407C00149000"),
        underlying="AAPL",
        asset_class=AssetClass.EQUITY,
        exchange="OPRA",
        quote_currency=usd,
        settlement_currency=usd,
        strike_currency=usd,
        price_precision=2,
        price_increment=Price.from_str("0.01"),
        multiplier=Quantity.from_int(100),
        lot_size=Quantity.from_int(1),
        option_kind=OptionKind.CALL,
        strike_price=Price.from_str("149.00"),
        activation_ns=0,
        expiration_ns=expiration_ns,
        ts_event=0,
        ts_init=0,
    )

    data_type = DataType("YieldCurve", {"curve_name": "USD"})
    curve = YieldCurve("USD", [0.0], [0.07], now_ns - 1, now_ns - 1)

    quotes = [
        QuoteTick(
            option.id,
            Price.from_str("10.50"),
            Price.from_str("10.60"),
            Quantity.from_int(100),
            Quantity.from_int(100),
            now_ns,
            now_ns,
        ),
        QuoteTick(
            underlying.id,
            Price.from_str("150.00"),
            Price.from_str("150.10"),
            Quantity.from_int(100),
            Quantity.from_int(100),
            now_ns,
            now_ns,
        ),
    ]

    strategy = _YieldCurveGreeksStrategy(
        StrategyConfig(
            strategy_id=StrategyId("YIELD-CURVE-GREEKS-STRATEGY"),
            log_events=False,
            log_commands=False,
        ),
    )

    strategy.data_type = data_type
    strategy.received = []
    strategy.option_id = option.id
    strategy.valuation_ns = now_ns

    engine = BacktestEngine(
        BacktestEngineConfig(
            bypass_logging=True,
            run_analysis=False,
        ),
    )

    engine.add_venue(
        venue=Venue("OPRA"),
        oms_type=OmsType.NETTING,
        account_type=AccountType.CASH,
        starting_balances=[Money(1_000_000.0, usd)],
        fee_model=MakerTakerFeeModel(maker_rate=Decimal(0), taker_rate=Decimal(0)),
    )
    engine.add_instrument(underlying)
    engine.add_instrument(option)
    engine.add_strategy(strategy)

    try:
        engine.add_data([CustomData(data_type, curve), *quotes], validate=True, sort=True)
        engine.run()

        assert [item.data.interest_rates for item in strategy.received] == [[0.07]]
        assert strategy.greeks.interest_rate == 0.07
    finally:
        engine.dispose()
