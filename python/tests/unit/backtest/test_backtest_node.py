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
Test backtest node behavior.
"""

from __future__ import annotations

import subprocess
import sys
import textwrap
from decimal import Decimal
from pathlib import Path

import pytest
from strategies import backtest_surface
from strategies.backtest_surface import QuoteCountActor
from strategies.backtest_surface import QuoteCountActorConfig
from strategies.backtest_surface import RoutedOrderExecutionAlgorithm
from strategies.backtest_surface import RoutedOrderExecutionAlgorithmConfig
from strategies.backtest_surface import RoutedOrderProbe
from strategies.backtest_surface import RoutedOrderProbeConfig
from strategies.backtest_surface import StreamingWhipsaw
from strategies.backtest_surface import StreamingWhipsawConfig

from nautilus_trader.analysis import TearsheetConfig
from nautilus_trader.analysis import TearsheetStatsTableChart
from nautilus_trader.analysis import create_tearsheet
from nautilus_trader.analysis import tearsheet
from nautilus_trader.analysis.reporter import ReportProvider
from nautilus_trader.backtest import BacktestDataConfig
from nautilus_trader.backtest import BacktestEngine
from nautilus_trader.backtest import BacktestEngineConfig
from nautilus_trader.backtest import BacktestNode
from nautilus_trader.backtest import BacktestRunConfig
from nautilus_trader.backtest import BacktestVenueConfig
from nautilus_trader.common import ImportableActorConfig
from nautilus_trader.config import RiskEngineConfig
from nautilus_trader.core import UUID4
from nautilus_trader.execution import MakerTakerFeeModel
from nautilus_trader.execution import StaticLatencyModel
from nautilus_trader.model import AccountType
from nautilus_trader.model import BookType
from nautilus_trader.model import Currency
from nautilus_trader.model import ExecAlgorithmId
from nautilus_trader.model import InstrumentId
from nautilus_trader.model import Money
from nautilus_trader.model import NautilusDataType
from nautilus_trader.model import NautilusInstrumentType
from nautilus_trader.model import OmsType
from nautilus_trader.model import OrderStatus
from nautilus_trader.model import Price
from nautilus_trader.model import Quantity
from nautilus_trader.model import StandardMarginModel
from nautilus_trader.model import Venue
from nautilus_trader.persistence import DataCatalogConfig
from nautilus_trader.persistence import ParquetDataCatalog
from nautilus_trader.persistence import RotationConfig
from nautilus_trader.persistence import StreamingConfig
from nautilus_trader.trading import EmaCross
from nautilus_trader.trading import EmaCrossConfig
from nautilus_trader.trading import ExecutionAlgorithmConfig
from nautilus_trader.trading import ImportableExecutionAlgorithmConfig
from nautilus_trader.trading import ImportableStrategyConfig
from nautilus_trader.trading import SplitAlgorithm
from nautilus_trader.trading import TwapAlgorithm
from tests.providers import TestInstrumentProvider
from tests.stubs import TestDataProviderPyo3


def test_node_construction() -> None:
    """
    Test node construction.
    """
    venue = BacktestVenueConfig(
        name="SIM",
        oms_type=OmsType.HEDGING,
        account_type=AccountType.MARGIN,
        book_type=BookType.L1_MBP,
        starting_balances=["1_000_000 USD"],
        fee_model=MakerTakerFeeModel(
            maker_rate=Decimal(0),
            taker_rate=Decimal(0),
        ),
    )

    data = BacktestDataConfig(
        data_type=NautilusDataType.QuoteTick,
        catalog=DataCatalogConfig(path="/data/catalog"),
        instrument_id=InstrumentId.from_str("EUR/USD.SIM"),
    )

    config = BacktestRunConfig(venues=[venue], data=[data])
    node = BacktestNode([config])
    assert node is not None


@pytest.mark.skipif(sys.platform != "linux", reason="Exercises forked workers on Linux")
def test_node_reports_inherited_logging_thread() -> None:
    """
    Test that the default run config reports inherited logger errors.
    """
    script = textwrap.dedent(
        """
        import multiprocessing

        from nautilus_trader.backtest import BacktestEngine
        from nautilus_trader.backtest import BacktestEngineConfig
        from nautilus_trader.backtest import BacktestNode
        from nautilus_trader.backtest import BacktestRunConfig
        from nautilus_trader.backtest import BacktestVenueConfig
        from nautilus_trader.common import LogLevel
        from nautilus_trader.common import LoggerConfig


        def run_node():
            venue = BacktestVenueConfig(
                name="SIM",
                oms_type="NETTING",
                account_type="CASH",
                starting_balances=["1_000 USD"],
            )
            node = BacktestNode([BacktestRunConfig(venues=[venue], data=[])])
            try:
                node.run()
            except RuntimeError as e:
                return str(e)
            raise AssertionError("Expected an error for the inherited logging thread")


        config = BacktestEngineConfig(logging=LoggerConfig(stdout_level=LogLevel.OFF))
        engine = BacktestEngine(config)
        engine.dispose()
        del engine

        with multiprocessing.get_context("fork").Pool(1) as pool:
            error = pool.apply_async(run_node).get(timeout=5)
            assert error == (
                "Logging was initialized in another process. "
                "Use the 'spawn' multiprocessing start method"
            ), error
        """,
    )

    result = subprocess.run(
        [sys.executable, "-c", script],
        capture_output=True,
        check=False,
        text=True,
        encoding="utf-8",
        timeout=10,
    )

    assert result.returncode == 0, result.stderr


def test_node_installs_configured_margin_model() -> None:
    """
    Test node installs the configured margin model on the account.
    """
    instrument = TestInstrumentProvider.audusd_sim()

    venue = BacktestVenueConfig(
        name="SIM",
        oms_type=OmsType.HEDGING,
        account_type=AccountType.MARGIN,
        book_type=BookType.L1_MBP,
        starting_balances=["1_000_000 USD"],
        base_currency=Currency.from_str("USD"),
        default_leverage=Decimal(10),
        fee_model=MakerTakerFeeModel(
            maker_rate=Decimal(0),
            taker_rate=Decimal(0),
        ),
        margin_model=StandardMarginModel(),
    )

    config = BacktestRunConfig(
        venues=[venue],
        data=[],
        engine=BacktestEngineConfig(bypass_logging=True, run_analysis=False),
        dispose_on_completion=False,
    )

    node = BacktestNode([config])

    try:
        assert len(node.run()) == 1
        account = node.get_engine_cache(config.id).account_for_venue(Venue("SIM"))

        assert account is not None
        assert account.calculate_initial_margin(
            instrument=instrument,
            quantity=Quantity.from_int(10_000),
            price=Price.from_str("0.80000"),
        ) == Money.from_str("240.00 USD")
    finally:
        node.dispose()


def test_node_uses_margin_account_default_leverage() -> None:
    """
    Test node uses the low-level margin account leverage default.
    """
    venue = BacktestVenueConfig(
        name="SIM",
        oms_type=OmsType.NETTING,
        account_type=AccountType.MARGIN,
        book_type=BookType.L1_MBP,
        starting_balances=["1_000_000 USD"],
        base_currency=Currency.from_str("USD"),
        fee_model=MakerTakerFeeModel(
            maker_rate=Decimal(0),
            taker_rate=Decimal(0),
        ),
    )

    config = BacktestRunConfig(
        venues=[venue],
        data=[],
        engine=BacktestEngineConfig(bypass_logging=True, run_analysis=False),
        dispose_on_completion=False,
    )

    node = BacktestNode([config])

    try:
        assert len(node.run()) == 1
        account = node.get_engine_cache(config.id).account_for_venue(Venue("SIM"))

        assert account.default_leverage == Decimal(10)
    finally:
        node.dispose()


def test_node_applies_configured_latency_model(tmp_path: Path) -> None:
    """
    Test node applies configured latency during execution.
    """
    instrument = TestInstrumentProvider.ethusdt_binance()
    catalog_path = tmp_path / "catalog"
    catalog_path.mkdir()
    catalog = ParquetDataCatalog(str(catalog_path))
    quotes = _whipsaw_quotes(instrument, count=10)
    catalog.write_instruments([instrument])
    catalog.write_quotes(quotes)

    venue = BacktestVenueConfig(
        name="BINANCE",
        oms_type=OmsType.NETTING,
        account_type=AccountType.MARGIN,
        book_type=BookType.L1_MBP,
        starting_balances=["1_000_000 USDT"],
        fee_model=MakerTakerFeeModel(
            maker_rate=Decimal(0),
            taker_rate=Decimal(0),
        ),
        latency_model=StaticLatencyModel(base_latency_nanos=1_000_000_000),
    )

    data = BacktestDataConfig(
        data_type=NautilusDataType.QuoteTick,
        catalog=DataCatalogConfig(path=str(catalog_path)),
        instrument_id=instrument.id,
    )

    config = BacktestRunConfig(
        venues=[venue],
        data=[data],
        engine=BacktestEngineConfig(bypass_logging=True, run_analysis=False),
    )

    node = BacktestNode([config])

    try:
        node.build()
        node.add_strategy_from_config(
            config.id,
            ImportableStrategyConfig(
                strategy_path="tests.strategies.backtest_surface:StreamingWhipsaw",
                config_path="tests.strategies.backtest_surface:StreamingWhipsawConfig",
                config={
                    "instrument_id": str(instrument.id),
                    "trade_size": "1.00000",
                },
            ),
        )
        result = node.run()[0]

        assert result.backtest_end == quotes[-1].ts_event + 1_000_000_000
    finally:
        node.dispose()


def test_node_loads_every_instrument_class_from_one_instrument_config(tmp_path: Path) -> None:
    """
    Test an instrument data config loads definitions across instrument classes.
    """
    currency_pair = TestInstrumentProvider.audusd_sim()
    equity = TestInstrumentProvider.aapl_equity()
    catalog_path = tmp_path / "catalog"
    catalog_path.mkdir()
    ParquetDataCatalog(str(catalog_path)).write_instruments([currency_pair, equity])

    venues = [
        BacktestVenueConfig(
            name="SIM",
            oms_type=OmsType.NETTING,
            account_type=AccountType.MARGIN,
            book_type=BookType.L1_MBP,
            starting_balances=["1_000_000 USD"],
            fee_model=MakerTakerFeeModel(
                maker_rate=Decimal(0),
                taker_rate=Decimal(0),
            ),
        ),
        BacktestVenueConfig(
            name="XNAS",
            oms_type=OmsType.NETTING,
            account_type=AccountType.CASH,
            book_type=BookType.L1_MBP,
            starting_balances=["1_000_000 USD"],
            fee_model=MakerTakerFeeModel(
                maker_rate=Decimal(0),
                taker_rate=Decimal(0),
            ),
        ),
    ]

    data = BacktestDataConfig(
        data_type=NautilusDataType.Instrument,
        catalog=DataCatalogConfig(path=str(catalog_path)),
        instrument_ids=[currency_pair.id, equity.id],
    )

    config = BacktestRunConfig(
        venues=venues,
        data=[data],
        engine=BacktestEngineConfig(bypass_logging=True, run_analysis=False),
        dispose_on_completion=False,
    )

    node = BacktestNode([config])

    try:
        assert len(node.run()) == 1
        cache = node.get_engine_cache(config.id)

        assert sorted(str(instrument_id) for instrument_id in cache.instrument_ids()) == [
            str(equity.id),
            str(currency_pair.id),
        ]
    finally:
        node.dispose()


def test_node_filters_startup_instruments_by_instrument_type(tmp_path: Path) -> None:
    """
    Test instrument_type filters startup instruments by class.
    """
    currency_pair = TestInstrumentProvider.audusd_sim()
    equity = TestInstrumentProvider.aapl_equity()
    catalog_path = tmp_path / "catalog"
    catalog_path.mkdir()
    ParquetDataCatalog(str(catalog_path)).write_instruments([currency_pair, equity])

    venues = [
        BacktestVenueConfig(
            name="SIM",
            oms_type=OmsType.NETTING,
            account_type=AccountType.MARGIN,
            book_type=BookType.L1_MBP,
            starting_balances=["1_000_000 USD"],
            fee_model=MakerTakerFeeModel(
                maker_rate=Decimal(0),
                taker_rate=Decimal(0),
            ),
        ),
        BacktestVenueConfig(
            name="XNAS",
            oms_type=OmsType.NETTING,
            account_type=AccountType.CASH,
            book_type=BookType.L1_MBP,
            starting_balances=["1_000_000 USD"],
            fee_model=MakerTakerFeeModel(
                maker_rate=Decimal(0),
                taker_rate=Decimal(0),
            ),
        ),
    ]

    data = BacktestDataConfig(
        data_type=NautilusDataType.Instrument,
        catalog=DataCatalogConfig(path=str(catalog_path)),
        instrument_ids=[currency_pair.id, equity.id],
        instrument_type=NautilusInstrumentType.Equity,
    )

    config = BacktestRunConfig(
        venues=venues,
        data=[data],
        engine=BacktestEngineConfig(bypass_logging=True, run_analysis=False),
        dispose_on_completion=False,
    )

    node = BacktestNode([config])

    try:
        assert len(node.run()) == 1
        cache = node.get_engine_cache(config.id)

        assert [str(instrument_id) for instrument_id in cache.instrument_ids()] == [str(equity.id)]
    finally:
        node.dispose()


@pytest.mark.parametrize("from_config", [False, True])
def test_node_registers_actor_forms(tmp_path: Path, from_config: bool) -> None:
    """
    Test node actor registration forms receive runtime market data.
    """
    QuoteCountActor.reset_observations()
    node, config, instrument, quotes = _build_component_node(tmp_path, quote_count=4)

    try:
        if from_config:
            node.add_actor_from_config(
                config.id,
                ImportableActorConfig(
                    actor_path="strategies.backtest_surface:QuoteCountActor",
                    config_path="strategies.backtest_surface:QuoteCountActorConfig",
                    config={"instrument_id": str(instrument.id)},
                ),
            )
        else:
            node.add_actor(
                config.id,
                QuoteCountActor(QuoteCountActorConfig(instrument_id=str(instrument.id))),
            )

        node.run()

        assert QuoteCountActor.quote_count == len(quotes)
        assert QuoteCountActor.last_bid == quotes[-1].bid_price
    finally:
        node.dispose()


@pytest.mark.parametrize("from_config", [False, True])
def test_node_registers_strategy_forms(tmp_path: Path, from_config: bool) -> None:
    """
    Test node strategy registration forms submit orders at runtime.
    """
    node, config, instrument, _ = _build_component_node(tmp_path, quote_count=10)

    try:
        if from_config:
            node.add_strategy_from_config(
                config.id,
                ImportableStrategyConfig(
                    strategy_path="strategies.backtest_surface:StreamingWhipsaw",
                    config_path="strategies.backtest_surface:StreamingWhipsawConfig",
                    config={
                        "instrument_id": str(instrument.id),
                        "trade_size": "1.00000",
                    },
                ),
            )
        else:
            node.add_strategy(
                config.id,
                StreamingWhipsaw(
                    StreamingWhipsawConfig(
                        instrument_id=str(instrument.id),
                        trade_size="1.00000",
                    ),
                ),
            )

        result = node.run()[0]

        assert result.total_orders == 4
        assert result.total_positions == 2
    finally:
        node.dispose()


@pytest.mark.parametrize("from_config", [False, True])
def test_node_registers_execution_algorithm_forms(tmp_path: Path, from_config: bool) -> None:
    """
    Test node execution-algorithm registration forms receive routed orders.
    """
    RoutedOrderExecutionAlgorithm.reset_observations()
    node, config, instrument, _ = _build_component_node(tmp_path, quote_count=3)
    algorithm_id = ExecAlgorithmId("NODE-EXEC")

    try:
        if from_config:
            node.add_exec_algorithm_from_config(
                config.id,
                ImportableExecutionAlgorithmConfig(
                    exec_algorithm_path="strategies.backtest_surface:RoutedOrderExecutionAlgorithm",
                    config_path="strategies.backtest_surface:RoutedOrderExecutionAlgorithmConfig",
                    config={
                        "exec_algorithm_id": str(algorithm_id),
                        "log_events": False,
                        "log_commands": False,
                    },
                ),
            )
        else:
            node.add_exec_algorithm(
                config.id,
                RoutedOrderExecutionAlgorithm(
                    RoutedOrderExecutionAlgorithmConfig(
                        exec_algorithm_id=str(algorithm_id),
                        log_events=False,
                        log_commands=False,
                    ),
                ),
            )
        node.add_strategy_from_config(
            config.id,
            ImportableStrategyConfig(
                strategy_path="strategies.backtest_surface:RoutedOrderProbe",
                config_path="strategies.backtest_surface:RoutedOrderProbeConfig",
                config={
                    "instrument_id": str(instrument.id),
                    "trade_size": "0.10000",
                    "exec_algorithm_id": str(algorithm_id),
                },
            ),
        )

        result = node.run()[0]

        assert result.total_orders == 1
        assert RoutedOrderExecutionAlgorithm.received_exec_algorithm_ids == [algorithm_id]
        assert RoutedOrderExecutionAlgorithm.cache_instrument_ids == [str(instrument.id)]
    finally:
        node.dispose()


@pytest.mark.parametrize(
    ("algorithm_type", "params", "expected_quantities"),
    [
        (SplitAlgorithm, {"max_child_qty": "0.04"}, ["0.02", "0.04", "0.04"]),
        (TwapAlgorithm, {"horizon_secs": "4", "interval_secs": "1"}, ["0.025"] * 4),
    ],
)
def test_node_routes_orders_through_native_algorithm(
    tmp_path: Path,
    algorithm_type: type,
    params: dict[str, str],
    expected_quantities: list[str],
) -> None:
    """
    Test node registration of a native algorithm slices and fills a routed order.
    """
    node, config, instrument, _ = _build_component_node(tmp_path, quote_count=8)
    algorithm_id = ExecAlgorithmId("NODE-NATIVE")
    algorithm_config = ExecutionAlgorithmConfig(exec_algorithm_id=algorithm_id)

    try:
        with pytest.raises(RuntimeError, match="unknown-run"):
            node.add_exec_algorithm("unknown-run", algorithm_type(algorithm_config))

        node.add_exec_algorithm(config.id, algorithm_type(algorithm_config))
        with pytest.raises(RuntimeError, match="'NODE-NATIVE' is already registered"):
            node.add_exec_algorithm(config.id, algorithm_type(algorithm_config))

        node.add_strategy(
            config.id,
            RoutedOrderProbe(
                RoutedOrderProbeConfig(
                    instrument_id=str(instrument.id),
                    trade_size="0.10000",
                    exec_algorithm_id=str(algorithm_id),
                    exec_algorithm_params=params,
                ),
            ),
        )

        node.run()
        orders = node.get_engine_cache(config.id).orders()

        assert sorted(order.quantity.as_decimal() for order in orders) == [
            Decimal(quantity) for quantity in expected_quantities
        ]
        assert {order.status for order in orders} == {OrderStatus.FILLED}
        assert {order.exec_algorithm_id for order in orders} == {algorithm_id}
        assert len({order.exec_spawn_id for order in orders}) == 1
        assert [order.is_primary for order in orders].count(True) == 1
    finally:
        node.dispose()


@pytest.mark.parametrize("paced", [False, True])
def test_split_child_rate_limit_in_backtest(tmp_path: Path, paced: bool) -> None:
    """
    Test that pacing avoids throttling and exhaustion denies only the unsent remainder.
    """
    engine = BacktestEngineConfig(
        bypass_logging=True,
        run_analysis=False,
        risk_engine=RiskEngineConfig(max_order_submit_rate="1/00:00:01"),
    )

    node, config, instrument, quotes = _build_component_node(tmp_path, quote_count=6, engine=engine)

    params = {
        "max_child_qty": "0.04",
        "max_retries": "1",
        "retry_delay_secs": "0.25",
        "retry_max_elapsed_secs": "2",
    }

    if paced:
        params["min_interval_secs"] = "1"

    try:
        node.add_exec_algorithm(config.id, SplitAlgorithm(ExecutionAlgorithmConfig()))
        node.add_strategy(
            config.id,
            RoutedOrderProbe(
                RoutedOrderProbeConfig(
                    instrument_id=str(instrument.id),
                    trade_size="0.10000",
                    exec_algorithm_id="SPLIT",
                    exec_algorithm_params=params,
                ),
            ),
        )
        node.run()
        orders = node.get_engine_cache(config.id).orders()
        primary = next(order for order in orders if order.is_primary)
        children = [order for order in orders if order.is_spawned]

        assert {order.exec_spawn_id for order in orders} == {primary.client_order_id}
        if paced:
            assert sorted(order.ts_last for order in orders) == [
                quote.ts_event for quote in quotes[:3]
            ]
            assert {order.status for order in orders} == {OrderStatus.FILLED}
            assert primary.quantity.as_decimal() == Decimal("0.02")
        else:
            denied = [order for order in children if order.status == OrderStatus.DENIED]
            assert len(children) == 3
            assert len(denied) == 2
            assert {order.last_event.reason for order in denied} == {"RATE_LIMIT_EXCEEDED"}
            assert primary.last_event.reason == "RATE_LIMIT_RETRY_EXHAUSTED"
            assert primary.quantity.as_decimal() == Decimal("0.06")
            assert sum(order.filled_qty.as_decimal() for order in orders) == Decimal("0.04")
    finally:
        node.dispose()


def test_node_rejects_disposed_execution_algorithm_before_construction(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """
    Test node rejects a disposed execution algorithm before construction.
    """
    venue = BacktestVenueConfig(
        name="SIM",
        oms_type=OmsType.HEDGING,
        account_type=AccountType.MARGIN,
        book_type=BookType.L1_MBP,
        starting_balances=["1_000_000 USD"],
        fee_model=MakerTakerFeeModel(
            maker_rate=Decimal(0),
            taker_rate=Decimal(0),
        ),
    )

    config = BacktestRunConfig(
        venues=[venue],
        data=[],
        engine=BacktestEngineConfig(bypass_logging=True, run_analysis=False),
    )

    node = BacktestNode([config])
    constructor_calls: list[bool] = []

    class ConstructorProbe:
        def __init__(self) -> None:
            constructor_calls.append(True)

    monkeypatch.setattr(backtest_surface, "ConstructorProbe", ConstructorProbe, raising=False)

    try:
        assert len(node.run()) == 1

        with pytest.raises(RuntimeError, match="Cannot add components to disposed trader"):
            node.add_exec_algorithm_from_config(
                config.id,
                ImportableExecutionAlgorithmConfig(
                    exec_algorithm_path="strategies.backtest_surface:ConstructorProbe",
                    config_path="",
                    config={},
                ),
            )

        assert constructor_calls == []
    finally:
        node.dispose()


@pytest.mark.parametrize("replace_existing", [False, True])
def test_node_streams_output_to_new_or_replaced_directory(
    tmp_path: Path,
    replace_existing: bool,
) -> None:
    """
    Test configured streaming creates its run directory and replaces existing output.
    """
    instance_id = UUID4()
    output_path = tmp_path / "output"
    run_path = output_path / "backtest" / str(instance_id)
    sentinel = run_path / "stale.feather"
    if replace_existing:
        run_path.mkdir(parents=True)
        sentinel.write_bytes(b"stale")
    node, _config, _, _ = _build_component_node(
        tmp_path,
        quote_count=3,
        engine=BacktestEngineConfig(
            bypass_logging=True,
            run_analysis=False,
            instance_id=instance_id,
            streaming=StreamingConfig(
                writer_path=str(output_path),
                flush_interval_ms=1,
                replace_existing=replace_existing,
                rotation_config=RotationConfig.size(1),
            ),
        ),
    )

    try:
        assert run_path.is_dir()
        assert sentinel.exists() is False

        result = node.run()[0]
        files = list((output_path / "backtest" / str(result.instance_id)).rglob("*.feather"))
        quote_files = [path for path in files if "quotes" in str(path)]

        assert files
        assert len(quote_files) == 3
    finally:
        node.dispose()


def test_engine_reset_reopens_streaming_writer(tmp_path: Path) -> None:
    """
    Test a reset engine streams the rows of its next run.
    """
    instance_id = UUID4()
    output_path = tmp_path / "output"
    instrument = TestInstrumentProvider.ethusdt_binance()
    quotes = _whipsaw_quotes(instrument, count=3)

    engine = BacktestEngine(
        BacktestEngineConfig(
            bypass_logging=True,
            run_analysis=False,
            instance_id=instance_id,
            streaming=StreamingConfig(writer_path=str(output_path), flush_interval_ms=1),
        ),
    )

    engine.add_venue(
        venue=Venue("BINANCE"),
        oms_type=OmsType.NETTING,
        account_type=AccountType.MARGIN,
        starting_balances=[Money.from_str("1_000_000 USDT")],
        book_type=BookType.L1_MBP,
        fee_model=MakerTakerFeeModel(
            maker_rate=Decimal(0),
            taker_rate=Decimal(0),
        ),
    )
    engine.add_instrument(instrument)
    engine.add_data(quotes)

    try:
        engine.run()
        engine.reset()
        engine.run()
        streamed = ParquetDataCatalog(str(output_path)).read_backtest(str(instance_id))

        assert streamed == [quote for quote in quotes for _ in range(2)]
    finally:
        engine.dispose()


def test_engine_streaming_promotes_into_separate_catalog(tmp_path: Path) -> None:
    """
    Test streaming stages under the writer path and promotes into the catalog.
    """
    instance_id = UUID4()
    writer_path = tmp_path / "stream"
    catalog_path = tmp_path / "catalog"
    instrument = TestInstrumentProvider.ethusdt_binance()
    quotes = _whipsaw_quotes(instrument, count=3)

    engine = BacktestEngine(
        BacktestEngineConfig(
            bypass_logging=True,
            run_analysis=False,
            instance_id=instance_id,
            streaming=StreamingConfig(
                writer_path=str(writer_path),
                catalog=DataCatalogConfig(path=str(catalog_path)),
                data_types=[NautilusDataType.QuoteTick],
            ),
        ),
    )

    engine.add_venue(
        venue=Venue("BINANCE"),
        oms_type=OmsType.NETTING,
        account_type=AccountType.MARGIN,
        starting_balances=[Money.from_str("1_000_000 USDT")],
        book_type=BookType.L1_MBP,
        fee_model=MakerTakerFeeModel(
            maker_rate=Decimal(0),
            taker_rate=Decimal(0),
        ),
    )
    engine.add_instrument(instrument)
    engine.add_data(quotes)

    try:
        engine.run()
        promoted = ParquetDataCatalog(str(catalog_path)).query_quotes()

        assert promoted == quotes
        assert (writer_path / "backtest" / str(instance_id) / "quotes").is_dir()
        assert not (catalog_path / "backtest").exists()
    finally:
        engine.dispose()


def test_node_builds_with_configured_catalog(tmp_path: Path) -> None:
    """
    Test node construction registers an existing built-in catalog.
    """
    input_path = tmp_path / "input"

    engine = BacktestEngineConfig(
        bypass_logging=True,
        run_analysis=False,
        catalogs=[DataCatalogConfig(path=str(input_path), name="history")],
    )

    node, _, _, quotes = _build_component_node(
        tmp_path,
        quote_count=4,
        engine=engine,
    )

    try:
        assert node.run()[0].iterations == len(quotes)
    finally:
        node.dispose()


def test_node_rejects_invalid_configured_catalog_path(tmp_path: Path) -> None:
    """
    Test node construction consumes and validates configured catalogs.
    """
    engine = BacktestEngineConfig(
        bypass_logging=True,
        run_analysis=False,
        catalogs=[DataCatalogConfig(path="\0")],
    )

    with pytest.raises(RuntimeError, match="Failed to create data catalog"):
        _build_component_node(
            tmp_path,
            quote_count=1,
            engine=engine,
            raise_exception=True,
        )


def test_node_rejects_duplicate_configured_catalog_names(tmp_path: Path) -> None:
    """
    Test node construction rejects duplicate catalog names without panicking.
    """
    catalog = DataCatalogConfig(path=str(tmp_path), name="history")

    engine = BacktestEngineConfig(
        bypass_logging=True,
        run_analysis=False,
        catalogs=[catalog, catalog],
    )

    with pytest.raises(RuntimeError, match="Duplicate data catalog name 'history'"):
        _build_component_node(
            tmp_path,
            quote_count=1,
            engine=engine,
            raise_exception=True,
        )


@pytest.mark.parametrize("raise_exception", [True, False])
def test_node_run_fails_when_fill_cost_exceeds_cash_balance(
    tmp_path: Path,
    raise_exception: bool,
) -> None:
    """
    Test a fill the cash account cannot pay for fails the run per the error policy.
    """
    instrument = TestInstrumentProvider.aapl_equity()
    catalog = ParquetDataCatalog(str(tmp_path))
    catalog.write_instruments([instrument])
    catalog.write_quotes(
        [
            TestDataProviderPyo3.quote_tick(
                instrument_id=instrument.id,
                bid_price="99.99",
                ask_price="100.00",
                bid_size="250",
                ask_size="250",
            ),
        ],
    )

    venue = BacktestVenueConfig(
        name="XNAS",
        oms_type="NETTING",
        account_type="CASH",
        starting_balances=["250_001 USD"],
        book_type="L1_MBP",
        fee_model=MakerTakerFeeModel(maker_rate=Decimal(0), taker_rate=Decimal(0)),
    )

    data = BacktestDataConfig(
        data_type=NautilusDataType.QuoteTick,
        catalog=DataCatalogConfig(path=str(tmp_path)),
        instrument_id=instrument.id,
    )

    config = BacktestRunConfig(
        venues=[venue],
        data=[data],
        engine=BacktestEngineConfig(bypass_logging=True, run_analysis=False),
        raise_exception=raise_exception,
    )

    node = BacktestNode([config])
    node.build()
    node.add_strategy(
        config.id,
        StreamingWhipsaw(
            StreamingWhipsawConfig(instrument_id=str(instrument.id), trade_size="2500"),
        ),
    )

    try:
        if raise_exception:
            with pytest.raises(RuntimeError, match=r"balance would become negative: -21\.50 USD"):
                node.run()
        else:
            assert node.run() == []
    finally:
        node.dispose()


def test_node_empty_configs_raises() -> None:
    """
    Test node empty configs raises.
    """
    with pytest.raises(RuntimeError, match="At least one run config"):
        BacktestNode([])


def test_node_venue_mismatch_raises() -> None:
    """
    Test node venue mismatch raises.
    """
    venue = BacktestVenueConfig(
        name="SIM",
        oms_type=OmsType.HEDGING,
        account_type=AccountType.MARGIN,
        book_type=BookType.L1_MBP,
        starting_balances=["1_000_000 USD"],
        fee_model=MakerTakerFeeModel(
            maker_rate=Decimal(0),
            taker_rate=Decimal(0),
        ),
    )

    data = BacktestDataConfig(
        data_type=NautilusDataType.QuoteTick,
        catalog=DataCatalogConfig(path="/data/catalog"),
        instrument_id=InstrumentId.from_str("BTC/USDT.BINANCE"),
    )

    config = BacktestRunConfig(venues=[venue], data=[data])
    with pytest.raises(RuntimeError, match="No venue config found for venue"):
        BacktestNode([config])


def test_node_repr() -> None:
    """
    Test node repr.
    """
    venue = BacktestVenueConfig(
        name="SIM",
        oms_type=OmsType.HEDGING,
        account_type=AccountType.MARGIN,
        book_type=BookType.L1_MBP,
        starting_balances=["1_000_000 USD"],
        fee_model=MakerTakerFeeModel(
            maker_rate=Decimal(0),
            taker_rate=Decimal(0),
        ),
    )

    data = BacktestDataConfig(
        data_type=NautilusDataType.QuoteTick,
        catalog=DataCatalogConfig(path="/data/catalog"),
        instrument_id=InstrumentId.from_str("EUR/USD.SIM"),
    )

    config = BacktestRunConfig(venues=[venue], data=[data])
    node = BacktestNode([config])
    assert "BacktestNode" in repr(node)


def test_node_dispose() -> None:
    """
    Test node dispose.
    """
    venue = BacktestVenueConfig(
        name="SIM",
        oms_type=OmsType.HEDGING,
        account_type=AccountType.MARGIN,
        book_type=BookType.L1_MBP,
        starting_balances=["1_000_000 USD"],
        fee_model=MakerTakerFeeModel(
            maker_rate=Decimal(0),
            taker_rate=Decimal(0),
        ),
    )

    data = BacktestDataConfig(
        data_type=NautilusDataType.QuoteTick,
        catalog=DataCatalogConfig(path="/data/catalog"),
        instrument_id=InstrumentId.from_str("EUR/USD.SIM"),
    )

    config = BacktestRunConfig(venues=[venue], data=[data])
    node = BacktestNode([config])
    node.dispose()


@pytest.mark.parametrize(
    ("method_name", "args"),
    [
        ("get_engine_cache", ()),
        ("get_engine_portfolio", ()),
        ("generate_orders_report", ()),
        ("generate_order_fills_report", ()),
        ("generate_fills_report", ()),
        ("generate_positions_report", ()),
        ("generate_account_report", (Venue("SIM"),)),
    ],
)
def test_node_post_run_inspection_unknown_config_raises(
    method_name: str,
    args: tuple[object, ...],
) -> None:
    """
    Test node post run inspection unknown config raises.
    """
    venue = BacktestVenueConfig(
        name="SIM",
        oms_type=OmsType.HEDGING,
        account_type=AccountType.MARGIN,
        book_type=BookType.L1_MBP,
        starting_balances=["1_000_000 USD"],
        fee_model=MakerTakerFeeModel(
            maker_rate=Decimal(0),
            taker_rate=Decimal(0),
        ),
    )

    config = BacktestRunConfig(venues=[venue], data=[])
    node = BacktestNode([config])

    with pytest.raises(
        RuntimeError,
        match="No engine for run config 'missing': unknown run config ID",
    ) as exc_info:
        getattr(node, method_name)("missing", *args)

    assert config.id in str(exc_info.value)


@pytest.mark.parametrize("build_state", ["not_built", "suppressed_failure", "raised_failure"])
@pytest.mark.parametrize("method_name", ["get_engine_cache", "add_strategy_from_config"])
def test_node_missing_engine_explains_build_requirement(
    tmp_path: Path,
    build_state: str,
    method_name: str,
) -> None:
    """
    Test missing engine diagnostics before building and after build failures.
    """
    venue = BacktestVenueConfig(
        name="SIM",
        oms_type=OmsType.HEDGING,
        account_type=AccountType.MARGIN,
        book_type=BookType.L1_MBP,
        starting_balances=["1_000_000 USD"],
        fee_model=MakerTakerFeeModel(
            maker_rate=Decimal(0),
            taker_rate=Decimal(0),
        ),
    )

    data = BacktestDataConfig(
        data_type=NautilusDataType.QuoteTick,
        catalog=DataCatalogConfig(path=str(tmp_path)),
        instrument_id=InstrumentId.from_str("AAA.SIM"),
    )

    config = BacktestRunConfig(
        venues=[venue],
        data=[data],
        raise_exception=build_state == "raised_failure",
    )

    node = BacktestNode([config])

    if build_state == "raised_failure":
        with pytest.raises(RuntimeError, match="No instruments found"):
            node.build()
    elif build_state == "suppressed_failure":
        node.build()

    args = ()

    if method_name == "add_strategy_from_config":
        args = (
            ImportableStrategyConfig(
                strategy_path="tests.strategies.backtest_surface:StreamingWhipsaw",
                config_path="tests.strategies.backtest_surface:StreamingWhipsawConfig",
                config={"instrument_id": "AAA.SIM", "trade_size": "1.00000"},
            ),
        )

    with pytest.raises(
        RuntimeError,
        match=r"call build.*failed.*disposed",
    ):
        getattr(node, method_name)(config.id, *args)


def test_node_inspection_after_dispose_explains_missing_engine(tmp_path: Path) -> None:
    """
    Test explicit disposal removes a previously usable engine.
    """
    node, config, _, _ = _build_component_node(tmp_path, quote_count=1)
    node.get_engine_cache(config.id)
    node.dispose()

    with pytest.raises(RuntimeError, match="engine was disposed"):
        node.get_engine_cache(config.id)


def test_node_post_run_inspection_retains_exact_engine_state(tmp_path: Path) -> None:
    """
    Test node post run inspection retains exact engine state.
    """
    instrument = TestInstrumentProvider.ethusdt_binance()
    catalog_path = tmp_path / "catalog"
    catalog_path.mkdir()
    catalog = ParquetDataCatalog(str(catalog_path))
    quotes = _whipsaw_quotes(instrument, count=30)
    catalog.write_instruments([instrument])
    catalog.write_quotes(quotes)
    node, config = _build_ema_cross_node(
        str(catalog_path),
        instrument,
        chunk_size=7,
        dispose_on_completion=False,
    )

    try:
        result = node.run()[0]
        cache = node.get_engine_cache(config.id)
        portfolio = node.get_engine_portfolio(config.id)
        statistics = portfolio.statistics()
        account = cache.account_for_venue(Venue("BINANCE"))
        orders = cache.orders()
        positions = cache.positions()
        position_snapshots = cache.position_snapshots()

        orders_report = node.generate_orders_report(config.id)
        order_fills_report = node.generate_order_fills_report(config.id)
        fills_report = node.generate_fills_report(config.id)
        positions_report = node.generate_positions_report(config.id)
        account_report = node.generate_account_report(config.id, venue=Venue("BINANCE"))
        account_report_by_id = node.generate_account_report(config.id, account_id=account.id)

        with pytest.raises(ValueError, match="At least one of 'venue' or 'account_id'"):
            node.generate_account_report(config.id)

        assert cache.instrument_ids() == [instrument.id]
        assert cache.orders_total_count() == result.total_orders
        assert portfolio.account(venue=Venue("BINANCE")).id == account.id
        assert statistics.pnls.keys() == result.stats_pnls.keys()
        for currency in statistics.pnls:
            assert statistics.pnls[currency] == pytest.approx(
                result.stats_pnls[currency],
                nan_ok=True,
            )
        assert statistics.returns == pytest.approx(result.stats_returns, nan_ok=True)
        assert statistics.general == pytest.approx(result.stats_general, nan_ok=True)
        assert orders_report.equals(ReportProvider.generate_orders_report(orders))
        assert order_fills_report.equals(ReportProvider.generate_order_fills_report(orders))
        assert fills_report.equals(ReportProvider.generate_fills_report(orders))
        assert positions_report.equals(
            ReportProvider.generate_positions_report(positions, position_snapshots),
        )
        assert account_report.equals(ReportProvider.generate_account_report(account))
        assert account_report_by_id.equals(account_report)
    finally:
        node.dispose()


def test_result_tearsheet_rejects_default_disposed_node_state(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """
    Test result tearsheet rejects default disposed node state.
    """
    instrument = TestInstrumentProvider.ethusdt_binance()
    catalog_path = tmp_path / "catalog"
    catalog_path.mkdir()
    catalog = ParquetDataCatalog(str(catalog_path))
    catalog.write_instruments([instrument])
    catalog.write_quotes(_whipsaw_quotes(instrument, count=30))
    node, config = _build_ema_cross_node(str(catalog_path), instrument, chunk_size=7)

    try:
        result = node.run()[0]
        run_configs = node.configs

        monkeypatch.setattr(tearsheet, "PLOTLY_AVAILABLE", True)

        assert [run_config.id for run_config in run_configs] == [config.id]
        assert run_configs[0].dispose_on_completion is True
        with pytest.raises(ValueError, match="dispose_on_completion=False"):
            create_tearsheet(
                result,
                node=node,
                output_path=None,
                config=TearsheetConfig(charts=[TearsheetStatsTableChart()]),
            )
    finally:
        node.dispose()


def test_node_streaming_matches_oneshot_from_local_catalog(tmp_path: Path) -> None:
    """
    Test node streaming matches oneshot from local catalog.
    """
    instrument = TestInstrumentProvider.ethusdt_binance()
    catalog_path = tmp_path / "catalog"
    catalog_path.mkdir()
    catalog = ParquetDataCatalog(str(catalog_path))
    quotes = _whipsaw_quotes(instrument, count=30)
    catalog.write_instruments([instrument])
    catalog.write_quotes(quotes)

    oneshot = _run_ema_cross_node(str(catalog_path), instrument, chunk_size=None)
    streaming = _run_ema_cross_node(str(catalog_path), instrument, chunk_size=7)

    assert oneshot.iterations == streaming.iterations == len(quotes)
    assert oneshot.total_events == streaming.total_events
    assert oneshot.total_orders == streaming.total_orders
    assert oneshot.total_positions == streaming.total_positions
    assert oneshot.total_orders >= 4
    assert oneshot.total_positions >= 2
    assert oneshot.summary["orders.open"] == streaming.summary["orders.open"] == "0"
    assert oneshot.summary["orders.closed"] == streaming.summary["orders.closed"]
    assert oneshot.summary["positions.open"] == streaming.summary["positions.open"] == "0"
    assert oneshot.summary["positions.closed"] == streaming.summary["positions.closed"]


def _run_ema_cross_node(catalog_path: object, instrument: object, chunk_size: object) -> object:
    node, _ = _build_ema_cross_node(catalog_path, instrument, chunk_size)
    result = node.run()[0]
    node.dispose()
    return result


def _build_component_node(
    tmp_path: Path,
    quote_count: int,
    engine: BacktestEngineConfig | None = None,
    raise_exception: bool = False,
) -> tuple[BacktestNode, BacktestRunConfig, object, list[object]]:
    instrument = TestInstrumentProvider.ethusdt_binance()
    catalog_path = tmp_path / "input"
    catalog_path.mkdir()
    catalog = ParquetDataCatalog(str(catalog_path))
    quotes = _whipsaw_quotes(instrument, count=quote_count)
    catalog.write_instruments([instrument])
    catalog.write_quotes(quotes)

    venue = BacktestVenueConfig(
        name="BINANCE",
        oms_type="NETTING",
        account_type="MARGIN",
        starting_balances=["1_000_000 USDT"],
        book_type="L1_MBP",
        fee_model=MakerTakerFeeModel(
            maker_rate=Decimal(0),
            taker_rate=Decimal(0),
        ),
    )

    data = BacktestDataConfig(
        data_type=NautilusDataType.QuoteTick,
        catalog=DataCatalogConfig(path=str(catalog_path)),
        instrument_id=instrument.id,
    )

    config = BacktestRunConfig(
        venues=[venue],
        data=[data],
        engine=engine or BacktestEngineConfig(bypass_logging=True, run_analysis=False),
        dispose_on_completion=False,
        raise_exception=raise_exception,
    )

    node = BacktestNode([config])
    node.build()
    return node, config, instrument, quotes


def _build_ema_cross_node(
    catalog_path: object,
    instrument: object,
    chunk_size: object,
    dispose_on_completion: object = True,
) -> object:
    venue = BacktestVenueConfig(
        name="BINANCE",
        oms_type=OmsType.NETTING,
        account_type=AccountType.MARGIN,
        book_type=BookType.L1_MBP,
        starting_balances=["1_000_000 USDT"],
        fee_model=MakerTakerFeeModel(
            maker_rate=Decimal(0),
            taker_rate=Decimal(0),
        ),
    )

    data = BacktestDataConfig(
        data_type=NautilusDataType.QuoteTick,
        catalog=DataCatalogConfig(path=catalog_path),
        instrument_id=instrument.id,
    )

    config = BacktestRunConfig(
        venues=[venue],
        data=[data],
        engine=BacktestEngineConfig(bypass_logging=True, run_analysis=False),
        chunk_size=chunk_size,
        dispose_on_completion=dispose_on_completion,
    )

    node = BacktestNode([config])
    node.build()
    node.add_strategy(
        config.id,
        EmaCross(
            EmaCrossConfig(
                instrument_id=instrument.id,
                trade_size=Quantity.from_str("0.10000"),
                fast_period=3,
                slow_period=6,
            ),
        ),
    )
    return node, config


def _whipsaw_quotes(instrument: object, count: object) -> object:
    base_ns = 1_600_000_200_000_000_000
    quotes = []

    for i in range(count):
        mid = Decimal("2000.00") + (Decimal((i % 10) - 5) * Decimal(2))
        quotes.append(
            TestDataProviderPyo3.quote_tick(
                instrument_id=instrument.id,
                bid_price=mid - Decimal("0.05"),
                ask_price=mid + Decimal("0.05"),
                bid_size="10.00000",
                ask_size="10.00000",
                ts_event=base_ns + (i * 1_000_000_000),
                ts_init=base_ns + (i * 1_000_000_000),
            ),
        )

    return quotes
