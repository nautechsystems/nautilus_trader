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
Test registration of the bundled Rust components which Python constructs.
"""

import asyncio
from collections.abc import Callable
from collections.abc import Iterator

import pytest

from nautilus_trader.backtest import BacktestEngine
from nautilus_trader.backtest import BacktestEngineConfig
from nautilus_trader.backtest import BacktestNode
from nautilus_trader.common import Environment
from nautilus_trader.core import UUID4
from nautilus_trader.live import LiveExecutionEngineConfig
from nautilus_trader.live import LiveNode
from nautilus_trader.live import LiveNodeConfig
from nautilus_trader.model import ActorId
from nautilus_trader.model import BarType
from nautilus_trader.model import ClientId
from nautilus_trader.model import ClientOrderId
from nautilus_trader.model import ExecAlgorithmId
from nautilus_trader.model import InstrumentId
from nautilus_trader.model import MarketOrder
from nautilus_trader.model import OrderSide
from nautilus_trader.model import OrderStatus
from nautilus_trader.model import Quantity
from nautilus_trader.model import StrategyId
from nautilus_trader.model import TimeInForce
from nautilus_trader.model import TraderId
from nautilus_trader.testkit import DataTester
from nautilus_trader.testkit import DataTesterConfig
from nautilus_trader.testkit import ExecTester
from nautilus_trader.testkit import ExecTesterConfig
from nautilus_trader.testkit.functions import eventually
from nautilus_trader.trading import CompositeMarketMaker
from nautilus_trader.trading import CompositeMarketMakerConfig
from nautilus_trader.trading import DeltaNeutralVol
from nautilus_trader.trading import DeltaNeutralVolConfig
from nautilus_trader.trading import EmaCross
from nautilus_trader.trading import EmaCrossConfig
from nautilus_trader.trading import ExecutionAlgorithmConfig
from nautilus_trader.trading import GridMarketMaker
from nautilus_trader.trading import GridMarketMakerConfig
from nautilus_trader.trading import HurstVpinDirectional
from nautilus_trader.trading import HurstVpinDirectionalConfig
from nautilus_trader.trading import ImportableExecutionAlgorithmConfig
from nautilus_trader.trading import OrderBookImbalance
from nautilus_trader.trading import OrderBookImbalanceConfig
from nautilus_trader.trading import SplitAlgorithm
from nautilus_trader.trading import Strategy
from nautilus_trader.trading import TwapAlgorithm


INSTRUMENT_ID = InstrumentId.from_str("ETHUSDT.BINANCE")
QTY = Quantity.from_str("0.10000")


def _composite_market_maker_config(**kwargs: object) -> CompositeMarketMakerConfig:
    return CompositeMarketMakerConfig(
        instrument_id=INSTRUMENT_ID,
        signal_instrument_id=InstrumentId.from_str("BTCUSDT.BINANCE"),
        max_position=QTY,
        **kwargs,
    )


def _delta_neutral_vol_config(**kwargs: object) -> DeltaNeutralVolConfig:
    return DeltaNeutralVolConfig(
        option_family="BTC",
        hedge_instrument_id=INSTRUMENT_ID,
        client_id=ClientId("BINANCE"),
        **kwargs,
    )


def _ema_cross_config(**kwargs: object) -> EmaCrossConfig:
    return EmaCrossConfig(
        instrument_id=INSTRUMENT_ID,
        trade_size=QTY,
        **{"fast_period": 3, "slow_period": 6, **kwargs},
    )


def _grid_market_maker_config(**kwargs: object) -> GridMarketMakerConfig:
    return GridMarketMakerConfig(instrument_id=INSTRUMENT_ID, max_position=QTY, **kwargs)


def _hurst_vpin_directional_config(**kwargs: object) -> HurstVpinDirectionalConfig:
    return HurstVpinDirectionalConfig(
        instrument_id=INSTRUMENT_ID,
        bar_type=BarType.from_str(f"{INSTRUMENT_ID}-1-MINUTE-LAST-EXTERNAL"),
        trade_size=QTY,
        **kwargs,
    )


def _orderbook_imbalance_config(**kwargs: object) -> OrderBookImbalanceConfig:
    return OrderBookImbalanceConfig(instrument_id=INSTRUMENT_ID, max_trade_size=QTY, **kwargs)


EXAMPLE_STRATEGIES = [
    pytest.param(CompositeMarketMaker, _composite_market_maker_config, id="CompositeMarketMaker"),
    pytest.param(DeltaNeutralVol, _delta_neutral_vol_config, id="DeltaNeutralVol"),
    pytest.param(EmaCross, _ema_cross_config, id="EmaCross"),
    pytest.param(GridMarketMaker, _grid_market_maker_config, id="GridMarketMaker"),
    pytest.param(HurstVpinDirectional, _hurst_vpin_directional_config, id="HurstVpinDirectional"),
    pytest.param(OrderBookImbalance, _orderbook_imbalance_config, id="OrderBookImbalance"),
]


@pytest.fixture
def engine() -> Iterator[BacktestEngine]:
    """
    Backtest engine.
    """
    engine = BacktestEngine(BacktestEngineConfig(bypass_logging=True, run_analysis=False))
    yield engine
    engine.dispose()


@pytest.fixture
def live_node() -> Iterator[LiveNode]:
    """
    Live node without clients.
    """
    node = LiveNode.build(
        "TEST",
        LiveNodeConfig(
            trader_id=TraderId("NATIVE-001"),
            environment=Environment.SANDBOX,
            exec_engine=LiveExecutionEngineConfig(reconciliation=False),
            timeout_connection_secs=0,
            timeout_reconciliation_secs=0,
            timeout_portfolio_secs=0,
            timeout_disconnection_secs=0,
            delay_post_stop_secs=0,
        ),
    )
    yield node
    node.dispose()


@pytest.mark.parametrize("host_type", [BacktestEngine, BacktestNode, LiveNode])
@pytest.mark.parametrize(
    "method_name",
    ["add_builtin_actor", "add_builtin_strategy", "add_native_exec_algorithm"],
)
def test_name_based_registration_is_retired(host_type: type, method_name: str) -> None:
    """
    Test hosts expose no registration by type name.
    """
    assert not hasattr(host_type, method_name)


@pytest.mark.parametrize("host_name", ["engine", "live_node"])
@pytest.mark.parametrize(("strategy_type", "build_config"), EXAMPLE_STRATEGIES)
def test_example_strategy_registers_once_per_instance(
    request: pytest.FixtureRequest,
    host_name: str,
    strategy_type: type,
    build_config: Callable[..., object],
) -> None:
    """
    Test a host registers an example strategy, then refuses its instance and its ID.
    """
    host = request.getfixturevalue(host_name)
    config = build_config(strategy_id=StrategyId("NATIVE-007"), order_id_tag="007")
    strategy = strategy_type(config)
    host.add_strategy(strategy)

    with pytest.raises(RuntimeError, match="instance is already registered"):
        host.add_strategy(strategy)

    with pytest.raises(RuntimeError, match="order_id_tag conflict for '007'"):
        host.add_strategy(strategy_type(config))


@pytest.mark.parametrize(("strategy_type", "build_config"), EXAMPLE_STRATEGIES)
def test_example_strategy_validates_config(
    strategy_type: type,
    build_config: Callable[..., object],
) -> None:
    """
    Test construction rejects a config of another type and an invalid order ID tag.
    """
    with pytest.raises(TypeError, match="is not an instance of"):
        strategy_type(ExecutionAlgorithmConfig())

    with pytest.raises(ValueError, match="order_id_tag"):
        strategy_type(build_config(order_id_tag="0-1"))

    with pytest.raises(ValueError, match="non-ASCII char, was 'NATIVE-001-é'"):
        strategy_type(build_config(strategy_id=StrategyId("NATIVE-001"), order_id_tag="é"))


@pytest.mark.parametrize("period_name", ["fast_period", "slow_period"])
def test_ema_cross_rejects_zero_period(period_name: str) -> None:
    """
    Test construction rejects a zero EMA period.
    """
    with pytest.raises(ValueError, match="period must be > 0"):
        EmaCross(_ema_cross_config(**{period_name: 0}))


def test_testers_register_on_live_node_only(engine: BacktestEngine, live_node: LiveNode) -> None:
    """
    Test the testers register on a live node after a backtest engine refuses them.
    """
    actor = DataTester(DataTesterConfig(actor_id=ActorId("DATA-TESTER")))
    strategy = ExecTester(ExecTesterConfig(instrument_id=INSTRUMENT_ID, order_qty=QTY))

    with pytest.raises(RuntimeError, match="'DataTester' object is not an instance"):
        engine.add_actor(actor)

    with pytest.raises(RuntimeError, match="'ExecTester' object is not an instance"):
        engine.add_strategy(strategy)

    live_node.add_actor(actor)
    live_node.add_strategy(strategy)

    with pytest.raises(RuntimeError, match="DataTester instance is already registered"):
        live_node.add_actor(actor)

    with pytest.raises(RuntimeError, match="ExecTester instance is already registered"):
        live_node.add_strategy(strategy)

    with pytest.raises(RuntimeError, match="DATA-TESTER is already registered"):
        live_node.add_actor(DataTester(actor.config))


@pytest.mark.parametrize(
    ("order_id_tag", "message"),
    [
        ("0-1", "order_id_tag"),
        ("é", "non-ASCII char, was 'NATIVE-001-é'"),
    ],
)
def test_exec_tester_rejects_invalid_order_id_tag(order_id_tag: str, message: str) -> None:
    """
    Test the execution tester rejects an order ID tag which cannot form a strategy ID.
    """
    config = ExecTesterConfig(
        instrument_id=INSTRUMENT_ID,
        order_qty=QTY,
        strategy_id=StrategyId("NATIVE-001"),
        order_id_tag=order_id_tag,
    )

    with pytest.raises(ValueError, match=message):
        ExecTester(config)


@pytest.mark.parametrize("tester_type", [DataTester, ExecTester])
def test_tester_rejects_wrong_config_type(tester_type: type) -> None:
    """
    Test testers reject a config of another type.
    """
    with pytest.raises(TypeError, match="is not an instance of"):
        tester_type(ExecutionAlgorithmConfig())


@pytest.mark.parametrize("host_name", ["engine", "live_node"])
@pytest.mark.parametrize("algorithm_type", [SplitAlgorithm, TwapAlgorithm])
def test_native_algorithm_registers_from_importable_config(
    host_name: str,
    algorithm_type: type,
    request: pytest.FixtureRequest,
) -> None:
    """
    Test an importable config registers a native algorithm under its configured ID.
    """
    host = request.getfixturevalue(host_name)

    config = ImportableExecutionAlgorithmConfig(
        exec_algorithm_path=f"nautilus_trader.trading:{algorithm_type.__name__}",
        config_path="nautilus_trader.trading:ExecutionAlgorithmConfig",
        config={"exec_algorithm_id": "NATIVE-IMPORTED"},
    )

    host.add_exec_algorithm_from_config(config)

    with pytest.raises(RuntimeError, match="'NATIVE-IMPORTED' is already registered"):
        host.add_exec_algorithm_from_config(config)


class AlgorithmOrderStrategy(Strategy):
    """
    Submit one order to an execution algorithm on start.
    """

    exec_algorithm_id: ExecAlgorithmId

    def on_start(self) -> None:
        """
        On start.
        """
        client_order_id = ClientOrderId("O-NATIVE-ALGORITHM")
        self.submit_order(
            MarketOrder(
                trader_id=self.trader_id,
                strategy_id=self.strategy_id,
                instrument_id=INSTRUMENT_ID,
                client_order_id=client_order_id,
                order_side=OrderSide.BUY,
                quantity=QTY,
                init_id=UUID4(),
                ts_init=self.clock.timestamp_ns(),
                time_in_force=TimeInForce.GTC,
                reduce_only=False,
                quote_quantity=False,
                exec_algorithm_id=self.exec_algorithm_id,
                exec_spawn_id=client_order_id,
            ),
        )


@pytest.mark.asyncio
@pytest.mark.parametrize("algorithm_type", [SplitAlgorithm, TwapAlgorithm])
async def test_live_node_runs_native_algorithm(live_node: LiveNode, algorithm_type: type) -> None:
    """
    Test a started live node routes an order to its native algorithm.

    The node has no instrument, so the algorithm itself denies the order.

    """
    algorithm_id = ExecAlgorithmId("NATIVE-LIVE")
    config = ExecutionAlgorithmConfig(exec_algorithm_id=algorithm_id)
    live_node.add_exec_algorithm(algorithm_type(config))

    with pytest.raises(RuntimeError, match="'NATIVE-LIVE' is already registered"):
        live_node.add_exec_algorithm(algorithm_type(config))

    strategy = AlgorithmOrderStrategy()
    strategy.exec_algorithm_id = algorithm_id
    live_node.add_strategy(strategy)
    cache = live_node.cache
    handle = live_node.handle()
    task = asyncio.create_task(live_node.run_async())

    try:
        await eventually(lambda: handle.is_running, timeout_secs=10.0)
    finally:
        handle.stop()
        async with asyncio.timeout(10.0):
            await task

    (order,) = cache.orders()
    assert order.status == OrderStatus.DENIED
    assert order.last_event.reason == f"INSTRUMENT_NOT_FOUND: {INSTRUMENT_ID}"
