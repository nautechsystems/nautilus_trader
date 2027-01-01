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
Acceptance tests for the v2 BacktestEngine.

This suite mirrors the v1 acceptance suite under
`tests/acceptance_tests/test_backtest.py` so we can validate v2 feature parity. Tests
that depend on v2 features that have not yet been ported are marked with `pytest.skip`
and a `v2 missing: ...` reason.

Most magic-number assertions from the v1 suite (msgbus counts, exact balances) are not
replicated since v2's runtime has different internal counters; instead we assert on the
publicly-exposed `BacktestResult` (iterations, total_orders, total_positions,
total_events) and broad invariants (e.g. balance moved, ran without error). Tests may
pin exact values when the value itself is the public output contract under test, such as
`BacktestResult.summary`.

"""

from __future__ import annotations

import math
from decimal import Decimal

import pytest

from nautilus_trader.backtest import BacktestEngine
from nautilus_trader.backtest import BacktestEngineConfig
from nautilus_trader.execution import ExecutionEngineConfig
from nautilus_trader.execution import MakerTakerFeeModel
from nautilus_trader.model import AccountType
from nautilus_trader.model import AggressorSide
from nautilus_trader.model import BarType
from nautilus_trader.model import BettingInstrument
from nautilus_trader.model import BookAction
from nautilus_trader.model import BookOrder
from nautilus_trader.model import BookType
from nautilus_trader.model import Currency
from nautilus_trader.model import ExecAlgorithmId
from nautilus_trader.model import InstrumentId
from nautilus_trader.model import Money
from nautilus_trader.model import OmsType
from nautilus_trader.model import OrderBookDelta
from nautilus_trader.model import OrderBookDeltas
from nautilus_trader.model import OrderSide
from nautilus_trader.model import OrderStatus
from nautilus_trader.model import PositionSide
from nautilus_trader.model import Price
from nautilus_trader.model import Quantity
from nautilus_trader.model import QuoteTick
from nautilus_trader.model import Symbol
from nautilus_trader.model import TradeId
from nautilus_trader.model import TradeTick
from nautilus_trader.model import Venue
from nautilus_trader.risk import RiskEngineConfig
from nautilus_trader.trading import ExecutionAlgorithmConfig
from nautilus_trader.trading import ImportableStrategyConfig
from nautilus_trader.trading import TwapAlgorithm
from tests.providers import TestDataProvider
from tests.providers import TestInstrumentProvider


EMA_CROSS_STRATEGY = "strategies.ema_cross:EMACross"
EMA_CROSS_CONFIG = "strategies.ema_cross:EMACrossConfig"

BAR_ENTRY_EXIT_STRATEGY = "strategies.acceptance:BarEntryExit"
BAR_ENTRY_EXIT_CONFIG = "strategies.acceptance:BarEntryExitConfig"

TICK_SCHEDULED_STRATEGY = "strategies.acceptance:TickScheduled"
TICK_SCHEDULED_CONFIG = "strategies.acceptance:TickScheduledConfig"

MULTI_INSTRUMENT_TICK_SCHEDULED_STRATEGY = "strategies.acceptance:MultiInstrumentTickScheduled"
MULTI_INSTRUMENT_TICK_SCHEDULED_CONFIG = "strategies.acceptance:MultiInstrumentTickScheduledConfig"

CASCADING_STOP_STRATEGY = "strategies.acceptance:CascadingStop"
CASCADING_STOP_CONFIG = "strategies.acceptance:CascadingStopConfig"

MULTI_CASCADE_STRATEGY = "strategies.acceptance:MultiCascade"
MULTI_CASCADE_CONFIG = "strategies.acceptance:MultiCascadeConfig"

DUAL_TIMER_STRATEGY = "strategies.acceptance:DualTimer"
DUAL_TIMER_CONFIG = "strategies.acceptance:DualTimerConfig"

EMA_CROSS_STOP_ENTRY_STRATEGY = "strategies.acceptance:EMACrossStopEntry"
EMA_CROSS_STOP_ENTRY_CONFIG = "strategies.acceptance:EMACrossStopEntryConfig"

EMA_CROSS_TRAILING_STOP_STRATEGY = "strategies.acceptance:EMACrossTrailingStop"
EMA_CROSS_TRAILING_STOP_CONFIG = "strategies.acceptance:EMACrossTrailingStopConfig"

ORDER_BOOK_IMBALANCE_STRATEGY = "strategies.acceptance:OrderBookImbalance"
ORDER_BOOK_IMBALANCE_CONFIG = "strategies.acceptance:OrderBookImbalanceConfig"

EMA_CROSS_TRAILING_STOP_TAG = "ema-cross-trailing-stop"


def _engine(
    *,
    snapshot_orders: bool = False,
    snapshot_positions: bool = False,
    risk_bypass: bool = False,
) -> BacktestEngine:
    if snapshot_orders or snapshot_positions:
        exec_engine = ExecutionEngineConfig(
            snapshot_orders=snapshot_orders,
            snapshot_positions=snapshot_positions,
            snapshot_positions_interval_secs=10,
        )
    else:
        exec_engine = None

    config = BacktestEngineConfig(
        bypass_logging=True,
        run_analysis=False,
        exec_engine=exec_engine,
        risk_engine=RiskEngineConfig(bypass=True) if risk_bypass else None,
    )

    return BacktestEngine(config)


def _ema_config(
    instrument_id: InstrumentId,
    bar_type: object,
    trade_size: object = "1000000",
    fast: object = 10,
    slow: object = 20,
) -> object:
    return ImportableStrategyConfig(
        strategy_path=EMA_CROSS_STRATEGY,
        config_path=EMA_CROSS_CONFIG,
        config={
            "instrument_id": str(instrument_id),
            "bar_type": bar_type,
            "trade_size": trade_size,
            "fast_ema_period": fast,
            "slow_ema_period": slow,
        },
    )


def _canonical_summary_lines(summary: dict[str, str]) -> list[str]:
    return [f"{key}={summary[key]}" for key in sorted(summary)]


_BACKTEST_PARITY_TS_START = 1_577_836_800_000_000_000
_BACKTEST_PARITY_BID_PRICES = ("0.70000", "0.70000", "0.70010", "0.70020", "0.70020")
_BACKTEST_PARITY_ETH_BID_PRICES = ("2000.00", "2000.00", "2000.50", "2001.00", "2001.00")

_BACKTEST_PARITY_SUMMARY_LINES = [
    "account.SIM.balance.USD.free=1000017.20 USD",
    "account.SIM.balance.USD.locked=0.00 USD",
    "account.SIM.balance.USD.total=1000017.20 USD",
    "account.SIM.base_currency=USD",
    "account.SIM.event_count=3",
    "account.SIM.id=SIM-001",
    "account.SIM.type=MARGIN",
    "iterations=5",
    "orders.closed=2",
    "orders.emulated=0",
    "orders.inflight=0",
    "orders.open=0",
    "orders.total=2",
    "positions.closed=1",
    "positions.open=0",
    "positions.snapshots=0",
    "positions.total=1",
    "positions.total_with_snapshots=1",
    "total_events=4",
    "venues.total=1",
]

_BACKTEST_CASH_MARGIN_SUMMARY_LINES = [
    "account.BINANCE.balance.ETH.free=10.00000000 ETH",
    "account.BINANCE.balance.ETH.locked=0.00000000 ETH",
    "account.BINANCE.balance.ETH.total=10.00000000 ETH",
    "account.BINANCE.balance.USDT.free=100000.29995000 USDT",
    "account.BINANCE.balance.USDT.locked=0.00000000 USDT",
    "account.BINANCE.balance.USDT.total=100000.29995000 USDT",
    "account.BINANCE.base_currency=None",
    "account.BINANCE.event_count=3",
    "account.BINANCE.id=BINANCE-001",
    "account.BINANCE.type=CASH",
    "account.SIM.balance.USD.free=1000017.20 USD",
    "account.SIM.balance.USD.locked=0.00 USD",
    "account.SIM.balance.USD.total=1000017.20 USD",
    "account.SIM.base_currency=USD",
    "account.SIM.event_count=3",
    "account.SIM.id=SIM-001",
    "account.SIM.type=MARGIN",
    "iterations=10",
    "orders.closed=4",
    "orders.emulated=0",
    "orders.inflight=0",
    "orders.open=0",
    "orders.total=4",
    "positions.closed=2",
    "positions.open=0",
    "positions.snapshots=0",
    "positions.total=2",
    "positions.total_with_snapshots=2",
    "total_events=8",
    "venues.total=2",
]


class TestBacktestAcceptanceTestsUSDJPY:
    """
    Collect backtest acceptance tests usdjpy tests.
    """

    def setup_method(self) -> None:
        """
        Set up the test fixture.
        """
        self.engine = _engine(snapshot_orders=True, snapshot_positions=True)
        self.venue = Venue("SIM")
        self.usdjpy = TestInstrumentProvider.usdjpy_sim()

        self.engine.add_venue(
            venue=self.venue,
            oms_type=OmsType.HEDGING,
            account_type=AccountType.MARGIN,
            base_currency=Currency.from_str("USD"),
            starting_balances=[Money(1_000_000.0, Currency.from_str("USD"))],
            # FXRolloverInterestModule(records=[...]) supported in v2 via
            # InterestRateRecord; not exercised here for parity-validation focus.
            fee_model=MakerTakerFeeModel(
                maker_rate=Decimal("0.00002"),
                taker_rate=Decimal("0.00002"),
            ),
        )
        self.engine.add_instrument(self.usdjpy)

        ticks = TestDataProvider.quotes_from_fxcm_bars(
            self.usdjpy,
            bid_csv="fxcm/usdjpy-m1-bid-2013.csv",
            ask_csv="fxcm/usdjpy-m1-ask-2013.csv",
            max_rows=2_000,  # ~8k ticks (4 ticks/bar) - keeps suite under a minute
        )
        self.engine.add_data(ticks)

    def teardown_method(self) -> None:
        """
        Teardown method.
        """
        self.engine.dispose()

    def test_run_ema_cross_strategy(self) -> None:
        """
        Test run ema cross strategy.
        """
        self.engine.add_strategy_from_config(
            _ema_config(self.usdjpy.id, "USD/JPY.SIM-15-MINUTE-BID-INTERNAL"),
        )

        self.engine.run()
        result = self.engine.get_result()

        assert result.iterations > 0
        assert result.total_orders > 0
        assert result.total_positions > 0
        assert result.total_events > 0

    def test_rerun_ema_cross_strategy_returns_identical_performance(self) -> None:
        """
        Test rerun ema cross strategy returns identical performance.
        """
        self.engine.add_strategy_from_config(
            _ema_config(self.usdjpy.id, "USD/JPY.SIM-15-MINUTE-BID-INTERNAL"),
        )

        usd = Currency.from_str("USD")

        self.engine.run()
        result1 = self.engine.get_result()
        cache = self.engine.cache
        orders_total_1 = cache.orders_total_count()
        positions_total_1 = cache.positions_total_count()
        account_1 = cache.account_for_venue(self.venue)
        assert account_1 is not None
        balance_1 = account_1.balance_total(usd)
        event_count_1 = account_1.event_count

        self.engine.reset()
        self.engine.run()
        result2 = self.engine.get_result()
        cache = self.engine.cache
        orders_total_2 = cache.orders_total_count()
        positions_total_2 = cache.positions_total_count()
        account_2 = cache.account_for_venue(self.venue)
        assert account_2 is not None
        balance_2 = account_2.balance_total(usd)
        event_count_2 = account_2.event_count

        # Sanity: the strategy actually traded. Without these, the cross-run
        # equality assertions could pass trivially (e.g. a regression that
        # returns 0/None for both runs).
        assert result1.iterations > 0
        assert result1.total_orders > 0
        assert result1.total_positions > 0
        assert orders_total_1 > 0
        assert positions_total_1 > 0
        assert balance_1 is not None
        assert event_count_1 >= 1

        assert result1.iterations == result2.iterations
        assert result1.total_orders == result2.total_orders
        assert result1.total_positions == result2.total_positions
        assert orders_total_1 == orders_total_2
        assert positions_total_1 == positions_total_2
        assert balance_1 == balance_2
        assert event_count_1 == event_count_2

    def test_run_multiple_strategies(self) -> None:
        """
        Test run multiple strategies.
        """
        # v1 uses order_id_tag="001" / "002" to disambiguate two EMACross instances.
        # In v2 the StrategyConfig is a Rust @final type whose pyo3 init enforces
        # `strategy_id: StrategyId | None`, so we cannot route order_id_tag through
        # `super().__init__(**kwargs)`. EMACrossConfig instead exposes a string
        # strategy_id that the engine converts via `StrategyId.new_checked`.
        self.engine.add_strategy_from_config(
            ImportableStrategyConfig(
                strategy_path=EMA_CROSS_STRATEGY,
                config_path=EMA_CROSS_CONFIG,
                config={
                    "instrument_id": str(self.usdjpy.id),
                    "bar_type": "USD/JPY.SIM-15-MINUTE-BID-INTERNAL",
                    "trade_size": "1000000",
                    "fast_ema_period": 10,
                    "slow_ema_period": 20,
                    "strategy_id": "EMACross-001",
                },
            ),
        )
        self.engine.add_strategy_from_config(
            ImportableStrategyConfig(
                strategy_path=EMA_CROSS_STRATEGY,
                config_path=EMA_CROSS_CONFIG,
                config={
                    "instrument_id": str(self.usdjpy.id),
                    "bar_type": "USD/JPY.SIM-15-MINUTE-BID-INTERNAL",
                    "trade_size": "1000000",
                    "fast_ema_period": 20,
                    "slow_ema_period": 40,
                    "strategy_id": "EMACross-002",
                },
            ),
        )

        self.engine.run()
        result = self.engine.get_result()

        assert result.iterations > 0
        assert result.total_orders > 0
        assert result.total_positions > 0


class TestBacktestAcceptanceTestsGBPUSDBarsInternal:
    """
    Collect backtest acceptance tests gbpusdbars internal tests.
    """

    def setup_method(self) -> None:
        """
        Set up the test fixture.
        """
        self.engine = _engine(snapshot_orders=True, snapshot_positions=True)
        self.venue = Venue("SIM")
        self.gbpusd = TestInstrumentProvider.gbpusd_sim()

        self.engine.add_venue(
            venue=self.venue,
            oms_type=OmsType.HEDGING,
            account_type=AccountType.MARGIN,
            base_currency=Currency.from_str("GBP"),
            starting_balances=[Money(1_000_000.0, Currency.from_str("GBP"))],
            fee_model=MakerTakerFeeModel(
                maker_rate=Decimal("0.00002"),
                taker_rate=Decimal("0.00002"),
            ),
        )
        self.engine.add_instrument(self.gbpusd)

        ticks = TestDataProvider.quotes_from_fxcm_bars(
            self.gbpusd,
            bid_csv="fxcm/gbpusd-m1-bid-2012.csv",
            ask_csv="fxcm/gbpusd-m1-ask-2012.csv",
            max_rows=2_000,
        )
        self.engine.add_data(ticks)

    def teardown_method(self) -> None:
        """
        Teardown method.
        """
        self.engine.dispose()

    def test_run_ema_cross_with_five_minute_bar_spec(self) -> None:
        """
        Test run ema cross with five minute bar spec.
        """
        self.engine.add_strategy_from_config(
            _ema_config(self.gbpusd.id, "GBP/USD.SIM-5-MINUTE-MID-INTERNAL"),
        )

        self.engine.run()
        result = self.engine.get_result()

        assert result.iterations > 0
        assert result.total_orders > 0

    def test_run_ema_cross_stop_entry_trail_strategy(self) -> None:
        """
        Test run ema cross stop entry trail strategy.
        """
        self.engine.add_strategy_from_config(
            ImportableStrategyConfig(
                strategy_path=EMA_CROSS_STOP_ENTRY_STRATEGY,
                config_path=EMA_CROSS_STOP_ENTRY_CONFIG,
                config={
                    "instrument_id": str(self.gbpusd.id),
                    "bar_type": "GBP/USD.SIM-5-MINUTE-BID-INTERNAL",
                    "trade_size": "1000000",
                    "fast_ema_period": 10,
                    "slow_ema_period": 20,
                    "atr_period": 20,
                    "trailing_atr_multiple": 0.01,
                    "trailing_offset_type": "PRICE",
                    "trigger_type": "BID_ASK",
                },
            ),
        )

        self.engine.run()
        result = self.engine.get_result()
        trailing_stops = [
            order
            for order in self.engine.cache.orders()
            if order.tags and EMA_CROSS_TRAILING_STOP_TAG in order.tags
        ]

        assert result.iterations > 0
        assert result.total_orders > 0
        assert result.total_positions > 0
        assert result.total_events > 0
        assert trailing_stops
        assert self.engine.cache.positions_closed_count() > 0

    def test_run_ema_cross_stop_entry_trail_strategy_with_emulation(self) -> None:
        """
        Test run ema cross stop entry trail strategy with emulation.
        """
        self.engine.add_strategy_from_config(
            ImportableStrategyConfig(
                strategy_path=EMA_CROSS_TRAILING_STOP_STRATEGY,
                config_path=EMA_CROSS_TRAILING_STOP_CONFIG,
                config={
                    "instrument_id": str(self.gbpusd.id),
                    "bar_type": "GBP/USD.SIM-1-MINUTE-BID-INTERNAL",
                    "trade_size": "1000000",
                    "fast_ema_period": 10,
                    "slow_ema_period": 20,
                    "atr_period": 20,
                    "trailing_atr_multiple": 0.01,
                    "trailing_offset_type": "PRICE",
                    "trigger_type": "BID_ASK",
                    "emulation_trigger": "BID_ASK",
                },
            ),
        )

        self.engine.run()
        result = self.engine.get_result()
        trailing_stops = [
            order
            for order in self.engine.cache.orders()
            if order.tags and EMA_CROSS_TRAILING_STOP_TAG in order.tags
        ]

        assert result.iterations > 0
        assert result.total_orders > 0
        assert result.total_positions > 0
        assert result.total_events > 0
        assert any(order.status == OrderStatus.FILLED for order in trailing_stops)
        assert self.engine.cache.positions_closed_count() > 0

    def test_run_ema_cross_trailing_stop_activates_at_market(self) -> None:
        """
        Test run ema cross trailing stop activates at market.
        """
        # Regression for v1 parity: a trailing stop submitted with neither trigger_price nor
        # activation_price activates at market and its trigger materializes from trailing_offset
        # on the first update, so it can still trail and fill.
        self.engine.add_strategy_from_config(
            ImportableStrategyConfig(
                strategy_path=EMA_CROSS_TRAILING_STOP_STRATEGY,
                config_path=EMA_CROSS_TRAILING_STOP_CONFIG,
                config={
                    "instrument_id": str(self.gbpusd.id),
                    "bar_type": "GBP/USD.SIM-1-MINUTE-BID-INTERNAL",
                    "trade_size": "1000000",
                    "fast_ema_period": 10,
                    "slow_ema_period": 20,
                    "atr_period": 20,
                    "trailing_atr_multiple": 0.01,
                    "trailing_offset_type": "PRICE",
                    "trigger_type": "BID_ASK",
                    "emulation_trigger": "NO_TRIGGER",
                    "activate_at_market": True,
                },
            ),
        )

        self.engine.run()
        result = self.engine.get_result()
        trailing_stops = [
            order
            for order in self.engine.cache.orders()
            if order.tags and EMA_CROSS_TRAILING_STOP_TAG in order.tags
        ]

        assert result.iterations > 0
        assert result.total_orders > 0
        assert trailing_stops
        # Submitted with no trigger/activation; at least one still activates and fills.
        assert any(order.status == OrderStatus.FILLED for order in trailing_stops)
        # Every filled trailing stop had its trigger materialized (never stays None).
        assert all(
            order.trigger_price is not None
            for order in trailing_stops
            if order.status == OrderStatus.FILLED
        )


class TestBacktestAcceptanceTestsGBPUSDBarsExternal:
    """
    Collect backtest acceptance tests gbpusdbars external tests.
    """

    def setup_method(self) -> None:
        """
        Set up the test fixture.
        """
        self.engine = _engine(risk_bypass=True)
        self.venue = Venue("SIM")
        self.gbpusd = TestInstrumentProvider.gbpusd_sim()

        self.engine.add_venue(
            venue=self.venue,
            oms_type=OmsType.HEDGING,
            account_type=AccountType.MARGIN,
            base_currency=Currency.from_str("USD"),
            starting_balances=[Money(1_000_000.0, Currency.from_str("USD"))],
            fee_model=MakerTakerFeeModel(
                maker_rate=Decimal("0.00002"),
                taker_rate=Decimal("0.00002"),
            ),
        )
        self.engine.add_instrument(self.gbpusd)

        bid_bars = TestDataProvider.bars_from_fxcm_bars(
            self.gbpusd,
            bar_type=BarType.from_str("GBP/USD.SIM-1-MINUTE-BID-EXTERNAL"),
            bid_or_ask_csv="fxcm/gbpusd-m1-bid-2012.csv",
            max_rows=5_000,
        )
        ask_bars = TestDataProvider.bars_from_fxcm_bars(
            self.gbpusd,
            bar_type=BarType.from_str("GBP/USD.SIM-1-MINUTE-ASK-EXTERNAL"),
            bid_or_ask_csv="fxcm/gbpusd-m1-ask-2012.csv",
            max_rows=5_000,
        )
        self.engine.add_data(bid_bars)
        self.engine.add_data(ask_bars)

    def teardown_method(self) -> None:
        """
        Teardown method.
        """
        self.engine.dispose()

    def test_run_ema_cross_with_minute_bar_spec(self) -> None:
        """
        Test run ema cross with minute bar spec.
        """
        self.engine.add_strategy_from_config(
            _ema_config(self.gbpusd.id, "GBP/USD.SIM-1-MINUTE-BID-EXTERNAL"),
        )

        self.engine.run()
        result = self.engine.get_result()

        assert result.iterations > 0
        assert result.total_orders > 0
        assert result.total_positions > 0


class TestBacktestAcceptanceTestsBTCUSDTEmaCrossTWAP:
    """
    Collect backtest acceptance tests btcusdtema cross twap tests.
    """

    def setup_method(self) -> None:
        """
        Set up the test fixture.
        """
        self.engine = _engine(risk_bypass=True)
        self.venue = Venue("BINANCE")
        self.btcusdt = TestInstrumentProvider.btcusdt_binance()

        self.engine.add_venue(
            venue=self.venue,
            oms_type=OmsType.NETTING,
            account_type=AccountType.CASH,
            starting_balances=[
                Money(10.0, Currency.from_str("BTC")),
                Money(10_000_000.0, Currency.from_str("USDT")),
            ],
            fee_model=MakerTakerFeeModel(
                maker_rate=Decimal("0.001"),
                taker_rate=Decimal("0.001"),
            ),
        )
        self.engine.add_instrument(self.btcusdt)

    def teardown_method(self) -> None:
        """
        Teardown method.
        """
        self.engine.dispose()

    def test_run_ema_cross_with_minute_trade_bars(self) -> None:
        """
        Test run ema cross with minute trade bars.
        """
        bars = TestDataProvider.bars_from_binance_csv(
            self.btcusdt,
            bar_type=BarType.from_str("BTCUSDT.BINANCE-1-MINUTE-LAST-EXTERNAL"),
            csv_name="btc-perp-20211231-20220201_1m.csv",
            max_rows=5_000,
        )
        self.engine.add_data(bars)

        self.engine.add_exec_algorithm(
            TwapAlgorithm(ExecutionAlgorithmConfig(exec_algorithm_id=ExecAlgorithmId("TWAP"))),
        )
        self.engine.add_strategy_from_config(
            ImportableStrategyConfig(
                strategy_path="strategies.ema_cross_twap:EMACrossTWAP",
                config_path="strategies.ema_cross_twap:EMACrossTWAPConfig",
                config={
                    "instrument_id": str(self.btcusdt.id),
                    "bar_type": "BTCUSDT.BINANCE-1-MINUTE-LAST-EXTERNAL",
                    "trade_size": "0.010000",
                    "twap_horizon_secs": 10.0,
                    "twap_interval_secs": 2.5,
                },
            ),
        )

        self.engine.run()

        result = self.engine.get_result()
        orders = self.engine.cache.orders()
        primary_orders = [o for o in orders if o.is_primary]
        spawned_orders = [o for o in orders if o.is_spawned]
        assert result.iterations == len(bars)
        assert result.total_positions > 0
        assert primary_orders
        assert all(o.exec_algorithm_id == ExecAlgorithmId("TWAP") for o in orders)
        # 10s horizon / 2.5s interval = 4 slices: 3 spawned children, then the
        # reduced primary submits as the final slice.
        assert len(spawned_orders) == 3 * len(primary_orders)
        assert all(o.status == OrderStatus.FILLED for o in orders)

        # Each sequence conserves the configured trade size across its slices
        for primary in primary_orders:
            children = [o for o in spawned_orders if o.exec_spawn_id == primary.client_order_id]
            sequence_qty = primary.quantity.as_decimal() + sum(
                o.quantity.as_decimal() for o in children
            )
            assert sequence_qty == Decimal("0.010000")

    def test_run_ema_cross_with_trades_from_bar_data(self) -> None:
        """
        Test run ema cross with trade ticks from bar data.
        """
        bars = TestDataProvider.bars_from_binance_csv(
            self.btcusdt,
            bar_type=BarType.from_str("BTCUSDT.BINANCE-1-MINUTE-LAST-EXTERNAL"),
            csv_name="btc-perp-20211231-20220201_1m.csv",
            max_rows=5_000,
        )
        ticks: list[QuoteTick] = [
            QuoteTick(
                instrument_id=self.btcusdt.id,
                bid_price=px,
                ask_price=px,
                bid_size=Quantity(1.0, precision=self.btcusdt.size_precision),
                ask_size=Quantity(1.0, precision=self.btcusdt.size_precision),
                ts_event=bar.ts_event,
                ts_init=bar.ts_init,
            )
            for bar in bars
            for px in (bar.open, bar.high, bar.low, bar.close)
        ]
        self.engine.add_data(ticks)

        self.engine.add_strategy_from_config(
            _ema_config(
                self.btcusdt.id,
                "BTCUSDT.BINANCE-1-MINUTE-BID-INTERNAL",
                trade_size="0.001000",
            ),
        )

        self.engine.run()
        result = self.engine.get_result()
        assert result.iterations == len(ticks)
        assert result.total_events > 0


class TestBacktestAcceptanceTestsAUDUSD:
    """
    Collect backtest acceptance tests audusd tests.
    """

    def setup_method(self) -> None:
        """
        Set up the test fixture.
        """
        self.engine = _engine(snapshot_orders=True, snapshot_positions=True)
        self.venue = Venue("SIM")
        self.audusd = TestInstrumentProvider.audusd_sim()

        self.engine.add_venue(
            venue=self.venue,
            oms_type=OmsType.HEDGING,
            account_type=AccountType.MARGIN,
            base_currency=Currency.from_str("AUD"),
            starting_balances=[Money(1_000_000.0, Currency.from_str("AUD"))],
            fee_model=MakerTakerFeeModel(
                maker_rate=Decimal("0.00002"),
                taker_rate=Decimal("0.00002"),
            ),
        )
        self.engine.add_instrument(self.audusd)

        ticks = TestDataProvider.quotes_from_truefx_csv(
            self.audusd,
            csv_name="truefx/audusd-ticks.csv",
            max_rows=20_000,
        )
        self.engine.add_data(ticks)

    def teardown_method(self) -> None:
        """
        Teardown method.
        """
        self.engine.dispose()

    def test_run_ema_cross_with_minute_bar_spec(self) -> None:
        """
        Test run ema cross with minute bar spec.
        """
        self.engine.add_strategy_from_config(
            _ema_config(self.audusd.id, "AUD/USD.SIM-1-MINUTE-MID-INTERNAL"),
        )

        self.engine.run()
        result = self.engine.get_result()

        assert result.iterations > 0
        assert result.total_orders > 0
        assert result.total_positions > 0

    def test_run_ema_cross_with_tick_bar_spec(self) -> None:
        """
        Test run ema cross with tick bar spec.
        """
        self.engine.add_strategy_from_config(
            _ema_config(self.audusd.id, "AUD/USD.SIM-100-TICK-MID-INTERNAL"),
        )

        self.engine.run()
        result = self.engine.get_result()

        assert result.iterations > 0
        assert result.total_orders > 0


class TestBacktestAcceptanceTestsETHUSDT:
    """
    Collect backtest acceptance tests ethusdt tests.
    """

    def setup_method(self) -> None:
        """
        Set up the test fixture.
        """
        self.engine = _engine(snapshot_orders=True, snapshot_positions=True)
        self.venue = Venue("BINANCE")
        self.ethusdt = TestInstrumentProvider.ethusdt_binance()

        self.engine.add_venue(
            venue=self.venue,
            oms_type=OmsType.NETTING,
            account_type=AccountType.MARGIN,
            base_currency=None,
            starting_balances=[Money(1_000_000.0, Currency.from_str("USDT"))],
            fee_model=MakerTakerFeeModel(
                maker_rate=Decimal("0.0001"),
                taker_rate=Decimal("0.0001"),
            ),
        )
        self.engine.add_instrument(self.ethusdt)

        ticks = TestDataProvider.trades_from_binance_csv(
            self.ethusdt,
            csv_name="binance/ethusdt-trades.csv",
            max_rows=10_000,
        )
        self.engine.add_data(ticks)

    def teardown_method(self) -> None:
        """
        Teardown method.
        """
        self.engine.dispose()

    def test_run_ema_cross_with_tick_bar_spec(self) -> None:
        """
        Test run ema cross with tick bar spec.
        """
        self.engine.add_strategy_from_config(
            _ema_config(
                self.ethusdt.id,
                "ETHUSDT.BINANCE-250-TICK-LAST-INTERNAL",
                trade_size="100",
            ),
        )

        self.engine.run()
        result = self.engine.get_result()

        assert result.iterations > 0
        assert result.total_orders > 0


class TestBacktestAcceptanceTestsOrderBookImbalance:
    """
    Collect backtest acceptance tests order book imbalance tests.
    """

    def setup_method(self) -> None:
        """
        Set up the test fixture.
        """
        self.engine = _engine(risk_bypass=True)
        self.venue = Venue("BETFAIR")
        self.gbp = Currency.from_str("GBP")
        self.instrument = _betfair_betting_instrument(selection_id=19248890)

        self.engine.add_venue(
            venue=self.venue,
            oms_type=OmsType.NETTING,
            account_type=AccountType.BETTING,
            base_currency=self.gbp,
            starting_balances=[Money(100_000.0, self.gbp)],
            book_type=BookType.L2_MBP,
            fee_model=MakerTakerFeeModel(
                maker_rate=Decimal(0),
                taker_rate=Decimal(0),
            ),
        )
        self.engine.add_instrument(self.instrument)
        self.engine.add_data(_betfair_order_book_deltas(self.instrument))

    def teardown_method(self) -> None:
        """
        Teardown method.
        """
        self.engine.dispose()

    def test_run_order_book_imbalance(self) -> None:
        """
        Test run order book imbalance.
        """
        self.engine.add_strategy_from_config(
            ImportableStrategyConfig(
                strategy_path=ORDER_BOOK_IMBALANCE_STRATEGY,
                config_path=ORDER_BOOK_IMBALANCE_CONFIG,
                config={
                    "instrument_id": str(self.instrument.id),
                    "trade_size": "5.00",
                },
            ),
        )

        self.engine.run()
        result = self.engine.get_result()

        assert result.iterations == 1
        assert result.total_orders == 2
        assert result.total_positions == 1
        assert result.summary["venues.total"] == "1"
        assert result.summary["orders.closed"] == "2"
        assert result.summary["positions.closed"] == "1"


def _betfair_betting_instrument(selection_id: int) -> BettingInstrument:
    raw_symbol = Symbol(f"1-166811431-{selection_id}-None")
    gbp = Currency.from_str("GBP")

    return BettingInstrument(
        instrument_id=InstrumentId(raw_symbol, Venue("BETFAIR")),
        raw_symbol=raw_symbol,
        event_type_id=6423,
        event_type_name="American Football",
        competition_id=12282733,
        competition_name="NFL",
        event_id=29678534,
        event_name="NFL",
        event_country_code="GB",
        event_open_date=1644276600000000000,
        betting_type="ODDS",
        market_id="1-166811431",
        market_name="AFC Conference Winner",
        market_type="SPECIAL",
        market_start_time=1644276600000000000,
        selection_id=selection_id,
        selection_name="Kansas City Chiefs",
        selection_handicap=-9999999.0,
        currency=gbp,
        price_precision=2,
        size_precision=2,
        price_increment=Price.from_str("0.01"),
        size_increment=Quantity.from_str("0.01"),
        ts_event=0,
        ts_init=0,
    )


def _betfair_order_book_deltas(instrument: BettingInstrument) -> list[OrderBookDeltas]:
    ts = 1_600_000_000_000_000_000

    return [
        OrderBookDeltas(
            instrument_id=instrument.id,
            deltas=[
                OrderBookDelta(
                    instrument.id,
                    BookAction.ADD,
                    BookOrder(
                        OrderSide.BUY,
                        Price.from_decimal_dp(Decimal("1.99"), instrument.price_precision),
                        Quantity.from_decimal_dp(Decimal("250.00"), instrument.size_precision),
                        1,
                    ),
                    0,
                    1,
                    ts,
                    ts,
                ),
                OrderBookDelta(
                    instrument.id,
                    BookAction.ADD,
                    BookOrder(
                        OrderSide.SELL,
                        Price.from_decimal_dp(Decimal("2.00"), instrument.price_precision),
                        Quantity.from_decimal_dp(Decimal("10.00"), instrument.size_precision),
                        2,
                    ),
                    0,
                    2,
                    ts,
                    ts,
                ),
            ],
        ),
    ]


@pytest.mark.skip(reason="post-cutover: v1 Betfair data fixture + Python MarketMaker workflow")
class TestBacktestAcceptanceTestsMarketMaking:
    """
    Collect backtest acceptance tests market making tests.
    """

    def test_run_market_maker(self) -> None:
        """
        Test run market maker.
        """


def test_correct_account_balance_from_issue_2632() -> None:
    """
    Mirrors `test_correct_account_balance_from_issue_2632` from v1.

    https://github.com/nautechsystems/nautilus_trader/issues/2632

    """
    engine = _engine()
    venue = Venue("BINANCE")
    instrument = TestInstrumentProvider.btcusdt_perp_binance()

    engine.add_venue(
        venue=venue,
        oms_type=OmsType.NETTING,
        account_type=AccountType.MARGIN,
        base_currency=Currency.from_str("USDT"),
        starting_balances=[Money(1_000_000.0, Currency.from_str("USDT"))],
        fee_model=MakerTakerFeeModel(
            maker_rate=Decimal("0.000200"),
            taker_rate=Decimal("0.000180"),
        ),
    )
    engine.add_instrument(instrument)

    bars = TestDataProvider.bars_from_binance_csv(
        instrument,
        bar_type=BarType.from_str("BTCUSDT-PERP.BINANCE-1-MINUTE-LAST-EXTERNAL"),
        csv_name="btc-perp-20211231-20220201_1m.csv",
        max_rows=60,
    )
    engine.add_data(bars)

    quotes: list[QuoteTick] = [
        QuoteTick(
            instrument_id=instrument.id,
            bid_price=bar.close,
            ask_price=bar.close,
            bid_size=Quantity(1.0, precision=instrument.size_precision),
            ask_size=Quantity(1.0, precision=instrument.size_precision),
            ts_event=bar.ts_event,
            ts_init=bar.ts_init,
        )
        for bar in bars
    ]
    engine.add_data(quotes)

    engine.add_strategy_from_config(
        ImportableStrategyConfig(
            strategy_path=BAR_ENTRY_EXIT_STRATEGY,
            config_path=BAR_ENTRY_EXIT_CONFIG,
            config={
                "instrument_id": str(instrument.id),
                "bar_type": "BTCUSDT-PERP.BINANCE-1-MINUTE-LAST-EXTERNAL",
                "trade_size": "10.000",
                "entry_bar": 0,
                "exit_bar": 10,
            },
        ),
    )

    engine.run()
    result = engine.get_result()

    assert result.iterations > 0
    assert result.total_orders == 2
    assert result.total_positions >= 1

    account = engine.cache.account_for_venue(venue)
    assert account is not None
    usdt = Currency.from_str("USDT")
    snapshot_positions = len(engine.cache.position_snapshots())
    assert result.summary["iterations"] == str(result.iterations)
    assert result.summary["total_events"] == str(result.total_events)
    assert result.summary["orders.total"] == str(engine.cache.orders_total_count())
    assert result.summary["orders.open"] == str(engine.cache.orders_open_count())
    assert result.summary["orders.closed"] == str(engine.cache.orders_closed_count())
    assert result.summary["orders.emulated"] == str(engine.cache.orders_emulated_count())
    assert result.summary["orders.inflight"] == str(engine.cache.orders_inflight_count())
    assert result.summary["positions.total"] == str(engine.cache.positions_total_count())
    assert result.summary["positions.open"] == str(engine.cache.positions_open_count())
    assert result.summary["positions.closed"] == str(engine.cache.positions_closed_count())
    assert result.summary["positions.snapshots"] == str(snapshot_positions)
    assert result.summary["positions.total_with_snapshots"] == str(
        engine.cache.positions_total_count() + snapshot_positions,
    )
    assert result.summary["venues.total"] == "1"
    assert result.summary["account.BINANCE.id"] == str(account.id)
    assert result.summary["account.BINANCE.type"] == "MARGIN"
    assert result.summary["account.BINANCE.base_currency"] == "USDT"
    assert result.summary["account.BINANCE.event_count"] == str(account.event_count)
    assert result.summary["account.BINANCE.balance.USDT.total"] == str(
        account.balance_total(usdt),
    )
    assert result.summary["account.BINANCE.balance.USDT.free"] == str(
        account.balance_free(usdt),
    )
    assert result.summary["account.BINANCE.balance.USDT.locked"] == str(
        account.balance_locked(usdt),
    )
    assert _canonical_summary_lines(result.summary) == [
        "account.BINANCE.balance.USDT.free=1000542.91500000 USDT",
        "account.BINANCE.balance.USDT.locked=0.00000000 USDT",
        "account.BINANCE.balance.USDT.total=1000542.91500000 USDT",
        "account.BINANCE.base_currency=USDT",
        "account.BINANCE.event_count=3",
        "account.BINANCE.id=BINANCE-001",
        "account.BINANCE.type=MARGIN",
        "iterations=120",
        "orders.closed=2",
        "orders.emulated=0",
        "orders.inflight=0",
        "orders.open=0",
        "orders.total=2",
        "positions.closed=1",
        "positions.open=0",
        "positions.snapshots=0",
        "positions.total=1",
        "positions.total_with_snapshots=1",
        "total_events=4",
        "venues.total=1",
    ]

    engine.dispose()


def test_backtest_result_summary_parity_smoke() -> None:
    """
    Test backtest result summary parity smoke.
    """
    engine = _engine()
    venue = Venue("SIM")
    usd = Currency.from_str("USD")
    instrument = TestInstrumentProvider.audusd_sim()

    engine.add_venue(
        venue=venue,
        oms_type=OmsType.NETTING,
        account_type=AccountType.MARGIN,
        base_currency=usd,
        starting_balances=[Money(1_000_000.0, usd)],
        fee_model=MakerTakerFeeModel(
            maker_rate=Decimal("0.00002"),
            taker_rate=Decimal("0.00002"),
        ),
    )
    engine.add_instrument(instrument)
    engine.add_data(_backtest_parity_quotes(instrument))
    engine.add_strategy_from_config(
        ImportableStrategyConfig(
            strategy_path=TICK_SCHEDULED_STRATEGY,
            config_path=TICK_SCHEDULED_CONFIG,
            config={
                "instrument_id": str(instrument.id),
                "actions": [(2, "BUY", "100000"), (4, "SELL", "100000")],
            },
        ),
    )

    engine.run()
    result = engine.get_result()
    account = engine.cache.account_for_venue(venue)

    assert account is not None
    assert account.balance_total(usd) == Money(1_000_017.20, usd)
    assert account.balance_free(usd) == Money(1_000_017.20, usd)
    assert account.balance_locked(usd) == Money(0, usd)
    assert result.total_events == 4
    assert result.total_orders == 2
    assert engine.cache.orders_total_count() == 2
    assert engine.cache.orders_open_count() == 0
    assert engine.cache.orders_closed_count() == 2
    assert result.total_positions == 1
    assert engine.cache.positions_total_count() == 1
    assert engine.cache.positions_open_count() == 0
    assert engine.cache.positions_closed_count() == 1
    assert len(engine.cache.position_snapshots()) == 0
    assert _canonical_summary_lines(result.summary) == _BACKTEST_PARITY_SUMMARY_LINES

    engine.dispose()


def test_backtest_cash_margin_account_order_fill_position_parity_golden() -> None:
    """
    Test backtest cash margin account order fill position parity golden.
    """
    engine = _engine(risk_bypass=True)
    sim = Venue("SIM")
    binance = Venue("BINANCE")
    usd = Currency.from_str("USD")
    eth = Currency.from_str("ETH")
    usdt = Currency.from_str("USDT")
    audusd = TestInstrumentProvider.audusd_sim()
    ethusdt = TestInstrumentProvider.ethusdt_binance()

    engine.add_venue(
        venue=sim,
        oms_type=OmsType.NETTING,
        account_type=AccountType.MARGIN,
        base_currency=usd,
        starting_balances=[Money(1_000_000.0, usd)],
        fee_model=MakerTakerFeeModel(
            maker_rate=Decimal("0.00002"),
            taker_rate=Decimal("0.00002"),
        ),
    )
    engine.add_venue(
        venue=binance,
        oms_type=OmsType.NETTING,
        account_type=AccountType.CASH,
        starting_balances=[Money(10.0, eth), Money(100_000.0, usdt)],
        fee_model=MakerTakerFeeModel(
            maker_rate=Decimal("0.0001"),
            taker_rate=Decimal("0.0001"),
        ),
    )
    engine.add_instrument(audusd)
    engine.add_instrument(ethusdt)
    engine.add_data(_cash_margin_parity_quotes(audusd, _BACKTEST_PARITY_BID_PRICES))
    engine.add_data(_cash_margin_parity_quotes(ethusdt, _BACKTEST_PARITY_ETH_BID_PRICES))
    engine.add_strategy_from_config(
        ImportableStrategyConfig(
            strategy_path=MULTI_INSTRUMENT_TICK_SCHEDULED_STRATEGY,
            config_path=MULTI_INSTRUMENT_TICK_SCHEDULED_CONFIG,
            config={
                "instrument_actions": {
                    str(audusd.id): [(2, "BUY", "100000"), (4, "SELL", "100000")],
                    str(ethusdt.id): [(2, "BUY", "0.50000"), (4, "SELL", "0.50000")],
                },
            },
        ),
    )

    engine.run()
    result = engine.get_result()
    sim_account = engine.cache.account_for_venue(sim)
    binance_account = engine.cache.account_for_venue(binance)

    assert sim_account is not None
    assert binance_account is not None
    assert sim_account.balance_total(usd) == Money(1_000_017.20, usd)
    assert sim_account.balance_free(usd) == Money(1_000_017.20, usd)
    assert sim_account.balance_locked(usd) == Money(0, usd)
    assert binance_account.balance_total(eth) == Money(10.0, eth)
    assert binance_account.balance_free(eth) == Money(10.0, eth)
    assert binance_account.balance_locked(eth) == Money(0.0, eth)
    assert binance_account.balance_total(usdt) == Money(100_000.29995000, usdt)
    assert binance_account.balance_free(usdt) == Money(100_000.29995000, usdt)
    assert binance_account.balance_locked(usdt) == Money(0.0, usdt)

    assert result.iterations == 10
    assert result.total_events == 8
    assert result.total_orders == 4
    assert result.total_positions == 2
    assert engine.cache.orders_total_count() == 4
    assert engine.cache.orders_closed_count() == 4
    assert engine.cache.orders_open_count() == 0
    assert engine.cache.positions_total_count() == 2
    assert engine.cache.positions_closed_count() == 2
    assert engine.cache.positions_open_count() == 0
    assert len(engine.cache.position_snapshots()) == 0
    assert _canonical_summary_lines(result.summary) == _BACKTEST_CASH_MARGIN_SUMMARY_LINES

    aud_orders = {order.side: order for order in engine.cache.orders(instrument_id=audusd.id)}
    eth_orders = {order.side: order for order in engine.cache.orders(instrument_id=ethusdt.id)}
    _assert_filled_market_order(
        aud_orders[OrderSide.BUY],
        OrderSide.BUY,
        Quantity.from_int(100_000),
        Decimal("0.70000"),
        ["1.40 USD"],
    )
    _assert_filled_market_order(
        aud_orders[OrderSide.SELL],
        OrderSide.SELL,
        Quantity.from_int(100_000),
        Decimal("0.70020"),
        ["1.40 USD"],
    )
    _assert_filled_market_order(
        eth_orders[OrderSide.BUY],
        OrderSide.BUY,
        Quantity.from_str("0.50000"),
        Decimal("2000.00"),
        ["0.10000000 USDT"],
    )
    _assert_filled_market_order(
        eth_orders[OrderSide.SELL],
        OrderSide.SELL,
        Quantity.from_str("0.50000"),
        Decimal("2001.00"),
        ["0.10005000 USDT"],
    )
    _assert_closed_position(
        engine.cache.positions(instrument_id=audusd.id)[0],
        Decimal("0.7"),
        Decimal("0.7002"),
        Money(17.20, usd),
        ["2.80 USD"],
    )
    _assert_closed_position(
        engine.cache.positions(instrument_id=ethusdt.id)[0],
        Decimal("2000.0"),
        Decimal("2001.0"),
        Money(0.29995000, usdt),
        ["0.20005000 USDT"],
    )

    engine.dispose()


def _backtest_parity_quotes(instrument: object) -> list[QuoteTick]:
    quotes: list[QuoteTick] = []

    for idx, bid_price in enumerate(_BACKTEST_PARITY_BID_PRICES):
        ts = _BACKTEST_PARITY_TS_START + idx * 60_000_000_000
        quotes.append(
            QuoteTick(
                instrument_id=instrument.id,
                bid_price=Price.from_str(bid_price),
                ask_price=Price.from_str(bid_price),
                bid_size=Quantity.from_int(1_000_000),
                ask_size=Quantity.from_int(1_000_000),
                ts_event=ts,
                ts_init=ts,
            ),
        )
    return quotes


def _cash_margin_parity_quotes(
    instrument: object,
    bid_prices: tuple[str, ...],
) -> list[QuoteTick]:
    quotes: list[QuoteTick] = []

    for idx, bid_price in enumerate(bid_prices):
        ts = _BACKTEST_PARITY_TS_START + idx * 60_000_000_000
        quotes.append(
            QuoteTick(
                instrument_id=instrument.id,
                bid_price=Price.from_str(bid_price),
                ask_price=Price.from_str(bid_price),
                bid_size=Quantity(1_000_000, precision=instrument.size_precision),
                ask_size=Quantity(1_000_000, precision=instrument.size_precision),
                ts_event=ts,
                ts_init=ts,
            ),
        )
    return quotes


def _assert_filled_market_order(
    order: object,
    side: OrderSide,
    quantity: Quantity,
    avg_px: Decimal,
    commissions: list[str],
) -> None:
    assert order.side == side
    assert order.status == OrderStatus.FILLED
    assert order.quantity == quantity
    filled_qty = getattr(order, "filled_qty", None)
    if filled_qty is None:
        assert order.to_dict()["filled_qty"] == str(quantity)
    else:
        assert filled_qty == quantity
    order_avg_px = getattr(order, "avg_px", None)
    if order_avg_px is None:
        assert Decimal(order.to_dict()["avg_px"]) == avg_px
    else:
        assert order_avg_px == avg_px
    raw_commissions = order.commissions()
    values = raw_commissions.values() if hasattr(raw_commissions, "values") else raw_commissions
    assert [str(commission) for commission in values] == commissions


def _assert_closed_position(
    position: object,
    avg_px_open: Decimal,
    avg_px_close: Decimal,
    realized_pnl: Money,
    commissions: list[str],
) -> None:
    assert position.is_closed
    assert position.event_count == 2
    assert position.avg_px_open == avg_px_open
    assert position.avg_px_close == avg_px_close
    assert position.realized_pnl == realized_pnl
    assert [str(commission) for commission in position.commissions()] == commissions


def _build_pnl_quotes(audusd: object, periods: int, scenario: str) -> list[QuoteTick]:
    base_ns = 1_577_836_800_000_000_000  # 2020-01-01T00:00:00Z
    out: list[QuoteTick] = []

    for i in range(periods):
        if scenario == "multi_cycle":
            if i < 20:
                bid = 0.70000 + (i * 0.00002)
            elif i < 40:
                bid = 0.70040 - ((i - 20) * 0.00001)
            else:
                bid = 0.70020 - ((i - 40) * 0.00002)
        elif scenario == "flips":
            bid = 0.7 + i * 1e-05 if i < 40 else 0.7004 - (i - 40) * 1e-05
        elif scenario == "rising":
            bid = 0.70000 + (i * 0.00001)
        else:
            raise ValueError(scenario)

        ask = bid + 0.00002
        ts = base_ns + i * 60_000_000_000  # 1-minute spacing

        out.append(
            QuoteTick(
                instrument_id=audusd.id,
                bid_price=Price(bid, precision=5),
                ask_price=Price(ask, precision=5),
                bid_size=Quantity.from_int(1_000_000),
                ask_size=Quantity.from_int(1_000_000),
                ts_event=ts,
                ts_init=ts,
            ),
        )
    return out


class TestBacktestPnLAlignmentAcceptance:
    """
    Validates that PnL is consistently calculated across the system.

    The v1 suite asserts equality between trader.generate_positions_report,
    portfolio.realized_pnl, and account balance changes. The v2 tests cover the
    corresponding result summaries and post-run portfolio, cache, and account state.

    """

    def _build_engine(self, oms_type: object = OmsType.NETTING) -> tuple[BacktestEngine, object]:
        engine = _engine()
        audusd = TestInstrumentProvider.audusd_sim()
        engine.add_venue(
            venue=Venue("SIM"),
            oms_type=oms_type,
            account_type=AccountType.MARGIN,
            base_currency=Currency.from_str("USD"),
            starting_balances=[Money(1_000_000.0, Currency.from_str("USD"))],
            fee_model=MakerTakerFeeModel(
                maker_rate=Decimal("0.00002"),
                taker_rate=Decimal("0.00002"),
            ),
        )
        engine.add_instrument(audusd)
        return engine, audusd

    def test_pnl_alignment_multiple_position_cycles(self) -> None:
        """
        Test pnl alignment multiple position cycles.
        """
        engine, audusd = self._build_engine(oms_type=OmsType.NETTING)
        engine.add_data(_build_pnl_quotes(audusd, periods=70, scenario="multi_cycle"))

        actions = [
            [10, "BUY", "100000"],
            [20, "SELL", "100000"],
            [30, "BUY", "100000"],
            [40, "SELL", "100000"],
            [50, "SELL", "100000"],
            [60, "BUY", "100000"],
        ]

        engine.add_strategy_from_config(
            ImportableStrategyConfig(
                strategy_path=TICK_SCHEDULED_STRATEGY,
                config_path=TICK_SCHEDULED_CONFIG,
                config={"instrument_id": str(audusd.id), "actions": actions},
            ),
        )

        engine.run()
        result = engine.get_result()

        assert result.iterations == 70
        assert result.total_orders == len(actions)
        assert result.total_positions >= 1
        snapshot_positions = len(engine.cache.position_snapshots())
        positions_total = engine.cache.positions_total_count()
        total_positions_with_snapshots = positions_total + snapshot_positions
        assert snapshot_positions > 0
        assert total_positions_with_snapshots > positions_total
        assert result.total_positions == total_positions_with_snapshots
        assert result.summary["positions.total"] == str(positions_total)
        assert result.summary["positions.snapshots"] == str(snapshot_positions)
        assert result.summary["positions.total_with_snapshots"] == str(
            total_positions_with_snapshots,
        )
        engine.dispose()

    def test_pnl_alignment_position_flips(self) -> None:
        """
        Test pnl alignment position flips.
        """
        engine, audusd = self._build_engine(oms_type=OmsType.HEDGING)
        engine.add_data(_build_pnl_quotes(audusd, periods=100, scenario="flips"))

        actions = [
            [20, "BUY", "100000"],
            [40, "SELL", "150000"],
            [60, "BUY", "100000"],
            [80, "SELL", "50000"],
        ]

        engine.add_strategy_from_config(
            ImportableStrategyConfig(
                strategy_path=TICK_SCHEDULED_STRATEGY,
                config_path=TICK_SCHEDULED_CONFIG,
                config={"instrument_id": str(audusd.id), "actions": actions},
            ),
        )

        engine.run()
        result = engine.get_result()

        assert result.iterations == 100
        assert result.total_orders == len(actions)
        engine.dispose()

    def test_backtest_postrun_pnl_alignment(self) -> None:
        """
        Checks the shorter open-close-reopen scenario through BacktestResult.
        """
        engine, audusd = self._build_engine(oms_type=OmsType.NETTING)
        engine.add_data(_build_pnl_quotes(audusd, periods=35, scenario="rising"))

        actions = [
            [10, "BUY", "100000"],
            [20, "SELL", "100000"],
            [30, "BUY", "100000"],
        ]

        engine.add_strategy_from_config(
            ImportableStrategyConfig(
                strategy_path=TICK_SCHEDULED_STRATEGY,
                config_path=TICK_SCHEDULED_CONFIG,
                config={"instrument_id": str(audusd.id), "actions": actions},
            ),
        )

        engine.run()
        result = engine.get_result()

        assert result.iterations == 35
        assert result.total_orders == len(actions)
        engine.dispose()


@pytest.mark.parametrize(
    "oms_type",
    [
        pytest.param(OmsType.NETTING, id="netting"),
        pytest.param(OmsType.HEDGING, id="hedging"),
    ],
)
def test_backtest_postrun_realized_pnl_by_oms_type(oms_type: object) -> None:
    """
    Test backtest postrun realized pnl by oms type.
    """
    engine = _engine()
    audusd = TestInstrumentProvider.audusd_sim()
    engine.add_venue(
        venue=Venue("SIM"),
        oms_type=oms_type,
        account_type=AccountType.MARGIN,
        base_currency=Currency.from_str("USD"),
        starting_balances=[Money.from_str("1000000.00 USD")],
        fee_model=MakerTakerFeeModel(
            maker_rate=Decimal("0.00002"),
            taker_rate=Decimal("0.00002"),
        ),
    )
    engine.add_instrument(audusd)
    engine.add_data(_build_pnl_quotes(audusd, periods=70, scenario="multi_cycle"))

    actions = [
        [10, "BUY", "100000"],
        [20, "SELL", "100000"],
        [30, "BUY", "100000"],
        [40, "SELL", "100000"],
        [50, "SELL", "100000"],
        [60, "BUY", "100000"],
    ]

    engine.add_strategy_from_config(
        ImportableStrategyConfig(
            strategy_path=TICK_SCHEDULED_STRATEGY,
            config_path=TICK_SCHEDULED_CONFIG,
            config={"instrument_id": str(audusd.id), "actions": actions},
        ),
    )

    engine.run()
    result = engine.get_result()
    positions = engine.cache.positions()
    positions.sort(key=lambda position: str(position.id))
    snapshots = engine.cache.position_snapshots()

    assert result.iterations == 70
    assert result.total_orders == len(actions)

    if oms_type == OmsType.NETTING:
        assert engine.portfolio.realized_pnl(audusd.id) == Money.from_str("15.60 USD")
        assert result.total_positions == 3
        assert len(positions) == 1
        assert len(snapshots) == 2

        position = positions[0]
        assert position.side == PositionSide.FLAT
        assert position.quantity == Quantity.from_int(0)
        assert not position.is_open
        assert position.is_closed
        assert position.event_count == 2
        assert [snapshot.side for snapshot in snapshots] == [PositionSide.FLAT] * 2
        assert [snapshot.quantity for snapshot in snapshots] == [Quantity.from_int(0)] * 2
        assert [snapshot.is_open for snapshot in snapshots] == [False] * 2
        assert [snapshot.is_closed for snapshot in snapshots] == [True] * 2
        assert [snapshot.event_count for snapshot in snapshots] == [2] * 2
        assert [snapshot.realized_pnl for snapshot in snapshots] + [position.realized_pnl] == [
            Money.from_str("15.20 USD"),
            Money.from_str("-14.80 USD"),
            Money.from_str("15.20 USD"),
        ]
    else:
        assert engine.portfolio.realized_pnl(audusd.id) == Money.from_str("-8.40 USD")
        assert result.total_positions == 6
        assert len(positions) == 6
        assert snapshots == []
        assert [position.side for position in positions] == [
            PositionSide.LONG,
            PositionSide.SHORT,
            PositionSide.LONG,
            PositionSide.SHORT,
            PositionSide.SHORT,
            PositionSide.LONG,
        ]
        assert [position.quantity for position in positions] == [Quantity.from_int(100_000)] * 6
        assert [position.is_open for position in positions] == [True] * 6
        assert [position.is_closed for position in positions] == [False] * 6
        assert [position.event_count for position in positions] == [1] * 6
        assert [position.realized_pnl for position in positions] == [
            Money.from_str("-1.40 USD"),
        ] * 6

    engine.dispose()


def _build_audusd_engine_with_quotes(
    periods: int = 3,
    oms_type: object = OmsType.HEDGING,
) -> object:
    engine = _engine()
    audusd = TestInstrumentProvider.audusd_sim()
    engine.add_venue(
        venue=Venue("SIM"),
        oms_type=oms_type,
        account_type=AccountType.MARGIN,
        base_currency=Currency.from_str("USD"),
        starting_balances=[Money(1_000_000.0, Currency.from_str("USD"))],
        fee_model=MakerTakerFeeModel(
            maker_rate=Decimal("0.00002"),
            taker_rate=Decimal("0.00002"),
        ),
    )
    engine.add_instrument(audusd)

    base_ns = 1_577_836_800_000_000_000
    quotes: list[QuoteTick] = []

    for i in range(periods):
        ts = base_ns + i * 60_000_000_000
        bid = 0.70000 + i * 0.00001
        quotes.append(
            QuoteTick(
                instrument_id=audusd.id,
                bid_price=Price(bid, precision=5),
                ask_price=Price(bid + 0.00002, precision=5),
                bid_size=Quantity.from_int(1_000_000),
                ask_size=Quantity.from_int(1_000_000),
                ts_event=ts,
                ts_init=ts,
            ),
        )
    engine.add_data(quotes)
    return engine, audusd


class TestBacktestCommandSettling:
    """
    Collect backtest command settling tests.
    """

    def test_cascading_stop_loss_on_fill_processed_same_tick(self) -> None:
        """
        Test cascading stop loss on fill processed same tick.
        """
        engine, audusd = _build_audusd_engine_with_quotes(periods=3)

        engine.add_strategy_from_config(
            ImportableStrategyConfig(
                strategy_path=CASCADING_STOP_STRATEGY,
                config_path=CASCADING_STOP_CONFIG,
                config={
                    "instrument_id": str(audusd.id),
                    "trade_size": "100000",
                    "stop_price": "0.69950",
                },
            ),
        )

        engine.run()
        result = engine.get_result()

        # Entry market + cascading stop-market = 2 orders. Stop must be accepted at
        # the same tick as the entry fill (not stranded until the next data point).
        assert result.total_orders == 2
        engine.dispose()

    def test_multi_level_cascade_all_settled_same_tick(self) -> None:
        """
        Test multi level cascade all settled same tick.
        """
        engine, audusd = _build_audusd_engine_with_quotes(periods=3)

        engine.add_strategy_from_config(
            ImportableStrategyConfig(
                strategy_path=MULTI_CASCADE_STRATEGY,
                config_path=MULTI_CASCADE_CONFIG,
                config={
                    "instrument_id": str(audusd.id),
                    "trade_size": "100000",
                    "stop_price": "0.69950",
                    "limit_price": "0.70100",
                },
            ),
        )

        engine.run()
        result = engine.get_result()

        # Entry market + stop-market + limit = 3 orders, all on the same tick
        assert result.total_orders == 3
        engine.dispose()

    def test_all_same_timestamp_timer_commands_settled(self) -> None:
        """
        Test all same timestamp timer commands settled.
        """
        engine, audusd = _build_audusd_engine_with_quotes(periods=3)

        engine.add_strategy_from_config(
            ImportableStrategyConfig(
                strategy_path=DUAL_TIMER_STRATEGY,
                config_path=DUAL_TIMER_CONFIG,
                config={
                    "instrument_id": str(audusd.id),
                    "trade_size": "100000",
                    "alert_iso": "2020-01-01T00:00:30+00:00",
                },
            ),
        )

        engine.run()
        result = engine.get_result()

        # Two timers fire on the same timestamp → two market orders submitted.
        assert result.total_orders == 2
        engine.dispose()


@pytest.mark.skip(
    reason="post-cutover: databento data_utils/options/spreads",
)
class TestBacktestNodeWithBacktestDataIterator:
    """
    Collect backtest node with backtest data iterator tests.
    """

    def test_backtest_same_with_and_without_data_configs(self) -> None:
        """
        Test backtest same with and without data configs.
        """

    def test_spread_execution_functionality(self) -> None:
        """
        Test spread execution functionality.
        """

    def test_spread_quote_bars_values(self) -> None:
        """
        Test spread quote bars values.
        """

    def test_create_bars_with_fills_basic(self) -> None:
        """
        Test create bars with fills basic.
        """

    def test_create_tearsheet_with_bars_with_fills(self) -> None:
        """
        Test create tearsheet with bars with fills.
        """


@pytest.fixture
def usdjpy_engine_synthetic() -> object:
    """
    Usdjpy engine synthetic.
    """
    engine = _engine()
    venue = Venue("SIM")
    usdjpy = TestInstrumentProvider.usdjpy_sim()

    engine.add_venue(
        venue=venue,
        oms_type=OmsType.HEDGING,
        account_type=AccountType.MARGIN,
        base_currency=Currency.from_str("USD"),
        starting_balances=[Money(1_000_000.0, Currency.from_str("USD"))],
        fee_model=MakerTakerFeeModel(
            maker_rate=Decimal("0.00002"),
            taker_rate=Decimal("0.00002"),
        ),
    )
    engine.add_instrument(usdjpy)
    engine.add_data(TestDataProvider.usdjpy_quotes())
    yield engine, usdjpy
    engine.dispose()


def test_synthetic_run_ema_cross_strategy(usdjpy_engine_synthetic: object) -> None:
    """
    Test synthetic run ema cross strategy.
    """
    engine, usdjpy = usdjpy_engine_synthetic
    engine.add_strategy_from_config(
        _ema_config(usdjpy.id, "USD/JPY.SIM-1-MINUTE-BID-INTERNAL", trade_size="100000"),
    )
    engine.run()
    result = engine.get_result()

    assert result.iterations > 0
    assert result.total_orders > 0
    assert result.total_positions > 0
    assert result.total_events > 0


def test_synthetic_run_with_synthetic_trades() -> None:
    """
    Test synthetic run with synthetic trades.
    """
    engine = _engine()
    ethusdt = TestInstrumentProvider.ethusdt_binance()
    engine.add_venue(
        venue=Venue("BINANCE"),
        oms_type=OmsType.NETTING,
        account_type=AccountType.CASH,
        starting_balances=[
            Money(10.0, Currency.from_str("ETH")),
            Money(10_000_000.0, Currency.from_str("USDT")),
        ],
        fee_model=MakerTakerFeeModel(
            maker_rate=Decimal("0.0001"),
            taker_rate=Decimal("0.0001"),
        ),
    )
    engine.add_instrument(ethusdt)

    base_ns = 1_546_383_600_000_000_000
    ticks: list[TradeTick] = []

    for i in range(5_000):
        ts = base_ns + i * 500_000_000
        price = 1500.00 + 50.0 * math.sin(i / 200.0)
        ticks.append(
            TradeTick(
                instrument_id=ethusdt.id,
                price=Price(price, precision=2),
                size=Quantity(1.0, precision=5),
                aggressor_side=AggressorSide.BUY if i % 2 == 0 else AggressorSide.SELL,
                trade_id=TradeId(str(i)),
                ts_event=ts,
                ts_init=ts,
            ),
        )
    engine.add_data(ticks)
    engine.add_strategy_from_config(
        _ema_config(
            ethusdt.id,
            "ETHUSDT.BINANCE-100-TICK-LAST-INTERNAL",
            trade_size="0.10000",
        ),
    )

    engine.run()
    result = engine.get_result()

    assert result.iterations == len(ticks)
    assert result.total_events > 0
    engine.dispose()


def test_engine_construction() -> None:
    """
    Test engine construction.
    """
    config = BacktestEngineConfig()
    engine = BacktestEngine(config)
    assert engine.trader_id is not None
    assert engine.instance_id is not None
    assert engine.iteration == 0
    engine.dispose()


def test_engine_construction_with_bypass_logging() -> None:
    """
    Test engine construction with bypass logging.
    """
    config = BacktestEngineConfig(bypass_logging=True)
    engine = BacktestEngine(config)
    assert engine.iteration == 0
    engine.dispose()


def test_engine_run_empty_produces_zero_iterations() -> None:
    """
    Test engine run empty produces zero iterations.
    """
    engine = _engine()
    engine.add_venue(
        venue=Venue("SIM"),
        oms_type=OmsType.HEDGING,
        account_type=AccountType.MARGIN,
        starting_balances=[Money(1_000_000.0, Currency.from_str("USD"))],
        base_currency=Currency.from_str("USD"),
        fee_model=MakerTakerFeeModel(
            maker_rate=Decimal(0),
            taker_rate=Decimal(0),
        ),
    )
    engine.run()
    assert engine.get_result().iterations == 0
    engine.dispose()


def test_engine_reset_allows_rerun() -> None:
    """
    Test engine reset allows rerun.
    """
    engine = _engine()
    engine.add_venue(
        venue=Venue("SIM"),
        oms_type=OmsType.HEDGING,
        account_type=AccountType.MARGIN,
        starting_balances=[Money(1_000_000.0, Currency.from_str("USD"))],
        base_currency=Currency.from_str("USD"),
        fee_model=MakerTakerFeeModel(
            maker_rate=Decimal(0),
            taker_rate=Decimal(0),
        ),
    )
    engine.run()
    engine.reset()
    engine.run()
    assert engine.get_result().iterations == 0
    engine.dispose()


def test_engine_cache_shares_kernel_state() -> None:
    """
    Check the engine cache shares the kernel cache.

    The ``BacktestEngine.cache`` getter must return a wrapper backed by the kernel's own
    cache (not a fresh detached one).

    A regression that constructs a new ``Cache`` per call would silently break parity
    assertions in the rerun acceptance test.

    """
    engine = _engine()
    venue = Venue("SIM")
    instrument = TestInstrumentProvider.audusd_sim()
    engine.add_venue(
        venue=venue,
        oms_type=OmsType.HEDGING,
        account_type=AccountType.MARGIN,
        starting_balances=[Money(1_000_000.0, Currency.from_str("USD"))],
        base_currency=Currency.from_str("USD"),
        fee_model=MakerTakerFeeModel(
            maker_rate=Decimal("0.00002"),
            taker_rate=Decimal("0.00002"),
        ),
    )
    engine.add_instrument(instrument)

    cache_a = engine.cache
    cache_b = engine.cache

    # Both wrappers see the instrument written into the kernel cache by
    # `add_instrument`. A detached/fresh cache would return None here.
    assert cache_a.instrument(instrument.id) is not None
    assert cache_b.instrument(instrument.id) is not None
    engine.dispose()


def test_two_venues_with_separate_instruments() -> None:
    """
    Test two venues with separate instruments.
    """
    engine = _engine()
    engine.add_venue(
        venue=Venue("SIM"),
        oms_type=OmsType.HEDGING,
        account_type=AccountType.MARGIN,
        base_currency=Currency.from_str("USD"),
        starting_balances=[Money(1_000_000.0, Currency.from_str("USD"))],
        fee_model=MakerTakerFeeModel(
            maker_rate=Decimal(0),
            taker_rate=Decimal(0),
        ),
    )
    engine.add_venue(
        venue=Venue("BINANCE"),
        oms_type=OmsType.NETTING,
        account_type=AccountType.CASH,
        starting_balances=[
            Money(10.0, Currency.from_str("ETH")),
            Money(100_000.0, Currency.from_str("USDT")),
        ],
        fee_model=MakerTakerFeeModel(
            maker_rate=Decimal(0),
            taker_rate=Decimal(0),
        ),
    )

    venues = engine.list_venues()
    assert Venue("SIM") in venues
    assert Venue("BINANCE") in venues
    engine.dispose()
