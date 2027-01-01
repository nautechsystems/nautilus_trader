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
Test backtest engine surface behavior.
"""

from __future__ import annotations

from decimal import Decimal

import pytest
from strategies.backtest_surface import BookChurn
from strategies.backtest_surface import DoubleSpawnExecutionAlgorithm
from strategies.backtest_surface import MarketDataAuditActor
from strategies.backtest_surface import MarketDataAuditActorConfig
from strategies.backtest_surface import OversizedSpawnExecutionAlgorithm
from strategies.backtest_surface import RoutedOrderDataActorExecutionAlgorithm
from strategies.backtest_surface import RoutedOrderExecutionAlgorithm
from strategies.backtest_surface import RoutedOrderExecutionAlgorithmConfig
from strategies.backtest_surface import RoutedOrderProbe
from strategies.backtest_surface import RoutedOrderProbeConfig
from strategies.backtest_surface import StreamingWhipsaw
from strategies.backtest_surface import StreamingWhipsawConfig

from nautilus_trader.backtest import BacktestEngine
from nautilus_trader.backtest import BacktestEngineConfig
from nautilus_trader.backtest import SimulationModule
from nautilus_trader.backtest import SimulationModuleContext
from nautilus_trader.common import ImportableActorConfig
from nautilus_trader.execution import BestPriceFillModel
from nautilus_trader.execution import MakerTakerFeeModel
from nautilus_trader.execution import OneTickSlippageFillModel
from nautilus_trader.execution import StaticLatencyModel
from nautilus_trader.model import AccountType
from nautilus_trader.model import ActorId
from nautilus_trader.model import AggregationSource
from nautilus_trader.model import AggressorSide
from nautilus_trader.model import AssetClass
from nautilus_trader.model import Bar
from nautilus_trader.model import BarAggregation
from nautilus_trader.model import BarSpecification
from nautilus_trader.model import BarType
from nautilus_trader.model import BookAction
from nautilus_trader.model import BookOrder
from nautilus_trader.model import BookType
from nautilus_trader.model import Currency
from nautilus_trader.model import Equity
from nautilus_trader.model import ExecAlgorithmId
from nautilus_trader.model import FundingRateUpdate
from nautilus_trader.model import IndexPriceUpdate
from nautilus_trader.model import InstrumentClose
from nautilus_trader.model import InstrumentCloseType
from nautilus_trader.model import InstrumentId
from nautilus_trader.model import InstrumentStatus
from nautilus_trader.model import LeveragedMarginModel
from nautilus_trader.model import MarketStatusAction
from nautilus_trader.model import MarkPriceUpdate
from nautilus_trader.model import Money
from nautilus_trader.model import OmsType
from nautilus_trader.model import OptionContract
from nautilus_trader.model import OptionKind
from nautilus_trader.model import OrderBook
from nautilus_trader.model import OrderBookDelta
from nautilus_trader.model import OrderBookDeltas
from nautilus_trader.model import OrderBookDepth
from nautilus_trader.model import OrderSide
from nautilus_trader.model import OrderStatus
from nautilus_trader.model import Price
from nautilus_trader.model import PriceType
from nautilus_trader.model import Quantity
from nautilus_trader.model import QuoteTick
from nautilus_trader.model import SettlementType
from nautilus_trader.model import StandardMarginModel
from nautilus_trader.model import StrategyId
from nautilus_trader.model import Symbol
from nautilus_trader.model import TradeId
from nautilus_trader.model import TradeTick
from nautilus_trader.model import Venue
from nautilus_trader.risk import RiskEngineConfig
from nautilus_trader.trading import CompositeMarketMaker
from nautilus_trader.trading import CompositeMarketMakerConfig
from nautilus_trader.trading import Controller
from nautilus_trader.trading import EmaCross
from nautilus_trader.trading import EmaCrossConfig
from nautilus_trader.trading import ExecutionAlgorithmConfig
from nautilus_trader.trading import GridMarketMaker
from nautilus_trader.trading import GridMarketMakerConfig
from nautilus_trader.trading import ImportableControllerConfig
from nautilus_trader.trading import ImportableExecutionAlgorithmConfig
from nautilus_trader.trading import ImportableStrategyConfig
from nautilus_trader.trading import OrderBookImbalance
from nautilus_trader.trading import OrderBookImbalanceConfig
from nautilus_trader.trading import Strategy
from nautilus_trader.trading import TwapAlgorithm
from tests.providers import TestInstrumentProvider
from tests.unit.common.actor import ActorLifecycleController
from tests.unit.common.actor import ConfiguredIdProbeStrategy
from tests.unit.common.actor import ControllerCreatedActor
from tests.unit.common.actor import ControllerCreatedStrategy
from tests.unit.common.actor import CustomFieldStrategyCreatingController
from tests.unit.common.actor import NonStartingStrategyCreatingController
from tests.unit.common.actor import StrategyCreatingController
from tests.unit.common.actor import StrategyLifecycleController
from tests.unit.common.actor import TestControllerConfig


USD = Currency.from_str("USD")
USDT = Currency.from_str("USDT")


class RecordingSimulationModule(SimulationModule):
    """
    Record simulation module calls from the engine.
    """

    def __init__(self) -> None:
        """
        Initialize the recording state.
        """
        self.calls = 0
        self.context: SimulationModuleContext | None = None

    def process(self, ts_now: int, context: SimulationModuleContext) -> None:
        """
        Record one processing call and its context.
        """
        assert ts_now == 0
        self.calls += 1
        self.context = context


def test_add_venue_runs_python_simulation_module_with_read_only_context() -> None:
    """
    Test direct add venue dispatches a Python simulation module.
    """
    module = RecordingSimulationModule()
    engine = BacktestEngine(BacktestEngineConfig(bypass_logging=True, run_analysis=False))
    venue = Venue("SIM")
    engine.add_venue(
        venue=venue,
        oms_type=OmsType.NETTING,
        account_type=AccountType.MARGIN,
        starting_balances=[Money.from_str("1_000 USD")],
        base_currency=USD,
        fee_model=MakerTakerFeeModel(
            maker_rate=Decimal(0),
            taker_rate=Decimal(0),
        ),
        modules=[module],
    )

    engine.run()

    assert module.calls == 1
    assert module.context is not None
    assert module.context.venue == venue
    assert module.context.base_currency == USD
    assert module.context.instruments == []
    assert module.context.order_books == []
    assert module.context.positions == []
    with pytest.raises(AttributeError):
        module.context.venue = Venue("OTHER")
    engine.dispose()


def test_python_simulation_module_exception_propagates_from_run() -> None:
    """
    Test a Python simulation module exception stops the run with method context.
    """

    class FailingSimulationModule(SimulationModule):
        def process(self, _ts_now: int, _context: SimulationModuleContext) -> None:
            raise ValueError("module boom")

    engine = BacktestEngine(BacktestEngineConfig(bypass_logging=True, run_analysis=False))
    engine.add_venue(
        venue=Venue("SIM"),
        oms_type=OmsType.NETTING,
        account_type=AccountType.MARGIN,
        starting_balances=[Money.from_str("1_000 USD")],
        fee_model=MakerTakerFeeModel(
            maker_rate=Decimal(0),
            taker_rate=Decimal(0),
        ),
        modules=[FailingSimulationModule()],
    )

    with pytest.raises(
        RuntimeError,
        match=r"Simulation module 0 process failed: Python SimulationModule\.process failed: "
        r"ValueError: module boom",
    ):
        engine.run()

    engine.dispose()


def test_add_venue_uses_margin_account_default_leverage() -> None:
    """
    Test direct add venue uses the margin account leverage default.
    """
    engine = BacktestEngine(BacktestEngineConfig(bypass_logging=True, run_analysis=False))
    venue = Venue("SIM")
    engine.add_venue(
        venue=venue,
        oms_type=OmsType.NETTING,
        account_type=AccountType.MARGIN,
        starting_balances=[Money.from_str("1_000_000 USD")],
        base_currency=USD,
        fee_model=MakerTakerFeeModel(
            maker_rate=Decimal(0),
            taker_rate=Decimal(0),
        ),
    )
    engine.run()
    account = engine.cache.account_for_venue(venue)

    assert account.default_leverage == Decimal(10)
    engine.dispose()


@pytest.mark.parametrize(
    ("defer_option_settlement", "expected_settlement_price"),
    [
        (False, Price.from_str("5.00")),
        (True, Price.from_str("10.00")),
    ],
)
def test_add_venue_defer_option_settlement_controls_expiry_settlement_price(
    defer_option_settlement: bool,
    expected_settlement_price: Price,
) -> None:
    """
    Test direct add venue forwards defer_option_settlement to option expiry handling.
    """
    venue = Venue("OPRA")
    t_open = 1_000_000_000
    t_expiry = 2_000_000_000

    underlying = Equity(
        instrument_id=InstrumentId.from_str("AAPL.OPRA"),
        raw_symbol=Symbol("AAPL"),
        isin="US0378331005",
        currency=USD,
        price_precision=2,
        price_increment=Price.from_str("0.01"),
        lot_size=Quantity.from_int(1),
        ts_event=0,
        ts_init=0,
    )

    option = OptionContract(
        instrument_id=InstrumentId.from_str("AAPL250407C00150000.OPRA"),
        raw_symbol=Symbol("AAPL250407C00150000"),
        underlying="AAPL",
        underlying_instrument_id=underlying.id,
        settlement_type=SettlementType.CASH,
        asset_class=AssetClass.EQUITY,
        exchange="OPRA",
        quote_currency=USD,
        settlement_currency=USD,
        strike_currency=USD,
        price_precision=2,
        price_increment=Price.from_str("0.01"),
        multiplier=Quantity.from_int(100),
        lot_size=Quantity.from_int(1),
        option_kind=OptionKind.CALL,
        strike_price=Price.from_str("150.00"),
        activation_ns=0,
        expiration_ns=t_expiry,
        ts_event=0,
        ts_init=0,
    )

    class BuyOptionOnceStrategy(Strategy):
        def __init__(self) -> None:
            super().__init__()
            self._submitted = False
            self.fill_prices: list[Price] = []

        def on_start(self) -> None:
            self.subscribe_quotes(option.id)
            self.subscribe_trades(underlying.id)

        def on_quote(self, quote: QuoteTick) -> None:
            if not self._submitted and quote.instrument_id == option.id:
                self._submitted = True
                order = self.order_factory.market(
                    instrument_id=option.id,
                    order_side=OrderSide.BUY,
                    quantity=Quantity.from_int(1),
                )
                self.submit_order(order)

        def on_order_filled(self, event: object) -> None:
            self.fill_prices.append(event.last_px)  # type: ignore[attr-defined]

    strategy = BuyOptionOnceStrategy()
    engine = BacktestEngine(BacktestEngineConfig(bypass_logging=True, run_analysis=False))
    engine.add_venue(
        venue=venue,
        oms_type=OmsType.NETTING,
        account_type=AccountType.MARGIN,
        starting_balances=[Money.from_str("1_000_000 USD")],
        fee_model=MakerTakerFeeModel(
            maker_rate=Decimal(0),
            taker_rate=Decimal(0),
        ),
        defer_option_settlement=defer_option_settlement,
    )
    engine.add_instrument(underlying)
    engine.add_instrument(option)
    engine.add_strategy(strategy)
    engine.add_data(
        [
            TradeTick(
                underlying.id,
                Price.from_str("155.00"),
                Quantity.from_int(100),
                AggressorSide.BUY,
                TradeId("T1"),
                t_open,
                t_open,
            ),
            QuoteTick(
                option.id,
                Price.from_str("5.00"),
                Price.from_str("5.00"),
                Quantity.from_int(10),
                Quantity.from_int(10),
                t_open,
                t_open,
            ),
            QuoteTick(
                option.id,
                Price.from_str("5.00"),
                Price.from_str("5.00"),
                Quantity.from_int(10),
                Quantity.from_int(10),
                t_expiry,
                t_expiry,
            ),
            TradeTick(
                underlying.id,
                Price.from_str("160.00"),
                Quantity.from_int(100),
                AggressorSide.BUY,
                TradeId("T2"),
                t_expiry,
                t_expiry,
            ),
        ],
    )

    engine.run()

    assert strategy.fill_prices == [Price.from_str("5.00"), expected_settlement_price]
    engine.dispose()


@pytest.mark.parametrize(
    ("margin_model", "expected_margin"),
    [
        (StandardMarginModel(), Money.from_str("240.00 USD")),
        (LeveragedMarginModel(), Money.from_str("24.00 USD")),
    ],
)
def test_add_venue_installs_margin_model(
    margin_model: object,
    expected_margin: Money,
) -> None:
    """
    Test add venue installs each built-in margin model on the account.
    """
    engine = BacktestEngine(BacktestEngineConfig(bypass_logging=True, run_analysis=False))
    instrument = TestInstrumentProvider.audusd_sim()
    venue = Venue("SIM")
    engine.add_venue(
        venue=venue,
        oms_type=OmsType.NETTING,
        account_type=AccountType.MARGIN,
        starting_balances=[Money(1_000_000.0, USD)],
        base_currency=USD,
        default_leverage=Decimal(10),
        fee_model=MakerTakerFeeModel(
            maker_rate=Decimal(0),
            taker_rate=Decimal(0),
        ),
        margin_model=margin_model,
    )
    engine.run()
    account = engine.cache.account_for_venue(venue)

    assert account is not None
    assert (
        account.calculate_initial_margin(
            instrument=instrument,
            quantity=Quantity.from_int(10_000),
            price=Price.from_str("0.80000"),
        )
        == expected_margin
    )
    engine.dispose()


def test_add_venue_applies_static_latency_model() -> None:
    """
    Test add venue applies the configured static latency during execution.
    """
    engine = BacktestEngine(BacktestEngineConfig(bypass_logging=True, run_analysis=False))
    instrument = TestInstrumentProvider.audusd_sim()
    engine.add_venue(
        venue=Venue("SIM"),
        oms_type=OmsType.NETTING,
        account_type=AccountType.MARGIN,
        starting_balances=[Money(1_000_000.0, USD)],
        base_currency=USD,
        fee_model=MakerTakerFeeModel(
            maker_rate=Decimal(0),
            taker_rate=Decimal(0),
        ),
        latency_model=StaticLatencyModel(base_latency_nanos=1_000_000_000),
    )
    engine.add_instrument(instrument)
    engine.add_strategy(
        StreamingWhipsaw(
            StreamingWhipsawConfig(
                instrument_id=str(instrument.id),
                trade_size="100000",
            ),
        ),
    )
    quotes = _audusd_quotes(instrument, count=10)
    engine.add_data(quotes)
    engine.run()

    assert engine.backtest_end == quotes[-1].ts_event + 1_000_000_000
    engine.dispose()


def _aapl_equity(lot_size: int, ts_init: int) -> Equity:
    return Equity(
        instrument_id=InstrumentId.from_str("AAPL.XNAS"),
        raw_symbol=Symbol("AAPL"),
        isin="US0378331005",
        currency=USD,
        price_precision=2,
        price_increment=Price.from_str("0.01"),
        lot_size=Quantity.from_int(lot_size),
        ts_event=ts_init,
        ts_init=ts_init,
    )


def test_add_instrument_twice_keeps_the_first_definition() -> None:
    """
    Test re-adding an identical instrument is a no-op and a changed one raises.
    """
    engine = BacktestEngine(BacktestEngineConfig(bypass_logging=True, run_analysis=False))
    engine.add_venue(
        venue=Venue("XNAS"),
        oms_type=OmsType.NETTING,
        account_type=AccountType.CASH,
        starting_balances=[Money(1_000_000.0, USD)],
        base_currency=USD,
        fee_model=MakerTakerFeeModel(
            maker_rate=Decimal(0),
            taker_rate=Decimal(0),
        ),
    )
    instrument = _aapl_equity(lot_size=100, ts_init=0)
    engine.add_instrument(instrument)

    engine.add_instrument(_aapl_equity(lot_size=100, ts_init=1))
    with pytest.raises(RuntimeError, match="already registered with a different definition"):
        engine.add_instrument(_aapl_equity(lot_size=1, ts_init=0))

    cached = engine.cache.instrument(instrument.id)
    assert cached.lot_size == Quantity.from_int(100)
    assert cached.ts_init == 0
    engine.dispose()


@pytest.mark.parametrize(
    ("model_field", "expected_model"),
    [
        ("margin_model", "MarginModel"),
        ("latency_model", "LatencyModel"),
    ],
)
def test_add_venue_rejects_unsupported_models(
    model_field: str,
    expected_model: str,
) -> None:
    """
    Test add venue rejects unsupported model objects.
    """
    engine = BacktestEngine(BacktestEngineConfig(bypass_logging=True, run_analysis=False))

    with pytest.raises(TypeError, match=rf"^Cannot convert object to {expected_model}$"):
        engine.add_venue(
            venue=Venue("SIM"),
            oms_type=OmsType.NETTING,
            account_type=AccountType.MARGIN,
            starting_balances=[Money(1_000_000.0, USD)],
            **{model_field: object()},
            fee_model=MakerTakerFeeModel(
                maker_rate=Decimal(0),
                taker_rate=Decimal(0),
            ),
        )

    engine.dispose()


def test_add_venue_rejects_missing_fee_model() -> None:
    """
    Test add venue rejects missing fee model.
    """
    engine = BacktestEngine(BacktestEngineConfig(bypass_logging=True))
    with pytest.raises(ValueError, match="explicit fee_model"):
        engine.add_venue(
            venue=Venue("SIM"),
            oms_type=OmsType.NETTING,
            account_type=AccountType.MARGIN,
            base_currency=Currency.from_str("USD"),
            starting_balances=[Money(1_000_000.0, Currency.from_str("USD"))],
        )


def test_native_grid_market_maker_requotes_from_python_surface() -> None:
    """
    Test native grid market maker requotes from python surface.
    """
    engine = BacktestEngine(BacktestEngineConfig(bypass_logging=True, run_analysis=False))
    instrument = TestInstrumentProvider.ethusdt_binance()
    engine.add_venue(
        venue=Venue("BINANCE"),
        oms_type=OmsType.NETTING,
        account_type=AccountType.MARGIN,
        starting_balances=[Money(1_000_000.0, USDT)],
        base_currency=USDT,
        fill_model=BestPriceFillModel(prob_fill_on_limit=1.0, prob_slippage=0.0),
        fee_model=MakerTakerFeeModel(
            maker_rate=Decimal(0),
            taker_rate=Decimal(0),
        ),
        latency_model=StaticLatencyModel(base_latency_nanos=1_000),
    )
    engine.add_instrument(instrument)
    engine.add_strategy(
        GridMarketMaker(
            GridMarketMakerConfig(
                instrument_id=instrument.id,
                max_position=Quantity.from_str("10.00000"),
                trade_size=Quantity.from_str("0.10000"),
                num_levels=3,
                grid_step_bps=10,
                requote_threshold_bps=5,
            ),
        ),
    )

    engine.add_data(_crypto_quotes(instrument, count=20, mid_start=Decimal("2000.00")))
    engine.run()
    result = engine.get_result()

    assert result.iterations == 20
    assert result.total_orders >= 12
    assert result.summary["orders.open"] == "0"
    assert result.summary["orders.closed"] == result.summary["orders.total"]
    engine.dispose()


def test_native_composite_market_maker_reacts_to_signal_instrument() -> None:
    """
    Test native composite market maker reacts to signal instrument.
    """
    engine = BacktestEngine(BacktestEngineConfig(bypass_logging=True, run_analysis=False))
    traded = TestInstrumentProvider.ethusdt_binance()
    signal = TestInstrumentProvider.btcusdt_binance()
    engine.add_venue(
        venue=Venue("BINANCE"),
        oms_type=OmsType.NETTING,
        account_type=AccountType.MARGIN,
        starting_balances=[Money(1_000_000.0, USDT)],
        base_currency=USDT,
        fill_model=BestPriceFillModel(prob_fill_on_limit=1.0, prob_slippage=0.0),
        fee_model=MakerTakerFeeModel(
            maker_rate=Decimal(0),
            taker_rate=Decimal(0),
        ),
    )
    engine.add_instrument(traded)
    engine.add_instrument(signal)
    engine.add_strategy(
        CompositeMarketMaker(
            CompositeMarketMakerConfig(
                instrument_id=traded.id,
                signal_instrument_id=signal.id,
                max_position=Quantity.from_str("5.00000"),
                trade_size=Quantity.from_str("0.05000"),
                half_spread_bps=4,
                signal_skew_factor=0.15,
                signal_baseline=Price.from_str("30000.00"),
                requote_threshold_bps=3,
            ),
        ),
    )

    data = []
    data.extend(
        _crypto_quotes(signal, count=14, mid_start=Decimal("30000.00"), mid_step=Decimal(8)),
    )
    data.extend(
        _crypto_quotes(traded, count=14, mid_start=Decimal("2000.00"), mid_step=Decimal("0.80")),
    )
    engine.add_data(data)
    engine.run()
    result = engine.get_result()

    assert result.iterations == 28
    assert result.total_orders >= 2
    assert result.summary["orders.open"] == "0"
    engine.dispose()


def test_native_ema_cross_trades_whipsaw_quote_data() -> None:
    """
    Test native ema cross trades whipsaw quote data.
    """
    engine = BacktestEngine(BacktestEngineConfig(bypass_logging=True, run_analysis=False))
    instrument = TestInstrumentProvider.ethusdt_binance()
    engine.add_venue(
        venue=Venue("BINANCE"),
        oms_type=OmsType.NETTING,
        account_type=AccountType.MARGIN,
        starting_balances=[Money(1_000_000.0, USDT)],
        base_currency=USDT,
        fill_model=BestPriceFillModel(prob_fill_on_limit=1.0, prob_slippage=0.0),
        fee_model=MakerTakerFeeModel(
            maker_rate=Decimal(0),
            taker_rate=Decimal(0),
        ),
    )
    engine.add_instrument(instrument)
    engine.add_strategy(
        EmaCross(
            EmaCrossConfig(
                instrument_id=instrument.id,
                trade_size=Quantity.from_str("0.10000"),
                fast_period=3,
                slow_period=6,
            ),
        ),
    )

    engine.add_data(_crypto_whipsaw_quotes(instrument, count=30))
    engine.run()
    result = engine.get_result()

    assert result.iterations == 30
    assert result.total_orders >= 4
    assert result.total_positions >= 2
    assert result.summary["positions.open"] == "0"
    engine.dispose()


def test_native_orderbook_imbalance_dry_run_consumes_l2_book_deltas(capfd: object) -> None:
    """
    Test the native dry-run strategy consumes L2 book deltas without orders.
    """
    engine = BacktestEngine(BacktestEngineConfig(bypass_logging=True, run_analysis=False))
    instrument = TestInstrumentProvider.ethusdt_binance()
    engine.add_venue(
        venue=Venue("BINANCE"),
        oms_type=OmsType.NETTING,
        account_type=AccountType.MARGIN,
        starting_balances=[Money(1_000_000.0, USDT)],
        base_currency=USDT,
        book_type=BookType.L2_MBP,
        fee_model=MakerTakerFeeModel(
            maker_rate=Decimal(0),
            taker_rate=Decimal(0),
        ),
    )
    engine.add_instrument(instrument)
    engine.add_strategy(
        OrderBookImbalance(
            OrderBookImbalanceConfig(
                instrument_id=instrument.id,
                max_trade_size=Quantity.from_str("1.00000"),
                dry_run=True,
                log_interval=1,
            ),
        ),
    )

    engine.add_data(_book_deltas(instrument))
    engine.run()
    result = engine.get_result()
    captured = capfd.readouterr()

    assert "[ETHUSDT.BINANCE] summary: updates=5 signals=0 dry_run=true" in captured.out
    assert result.iterations == 5
    assert result.total_orders == 0
    assert result.total_positions == 0
    assert result.summary["orders.open"] == "0"
    assert result.summary["positions.open"] == "0"
    assert result.summary["venues.total"] == "1"
    engine.dispose()


def test_importable_actor_receives_quotes_and_interval_books() -> None:
    """
    Test importable actor receives quotes and interval books.
    """
    MarketDataAuditActor.reset_observations()
    engine = BacktestEngine(BacktestEngineConfig(bypass_logging=True, run_analysis=False))
    instrument = TestInstrumentProvider.ethusdt_binance()
    engine.add_venue(
        venue=Venue("BINANCE"),
        oms_type=OmsType.NETTING,
        account_type=AccountType.MARGIN,
        starting_balances=[Money(1_000_000.0, USDT)],
        base_currency=USDT,
        book_type=BookType.L2_MBP,
        fee_model=MakerTakerFeeModel(
            maker_rate=Decimal(0),
            taker_rate=Decimal(0),
        ),
    )
    engine.add_instrument(instrument)
    engine.add_actor_from_config(
        ImportableActorConfig(
            actor_path="strategies.backtest_surface:MarketDataAuditActor",
            config_path="strategies.backtest_surface:MarketDataAuditActorConfig",
            config={
                "instrument_id": str(instrument.id),
                "log_events": False,
            },
        ),
    )

    data = []
    data.extend(_crypto_quotes(instrument, count=4, mid_start=Decimal("2000.00")))
    data.extend(_book_snapshot_deltas(instrument, count=4))
    engine.add_data(data)
    engine.run()
    result = engine.get_result()

    assert result.iterations == 8
    assert result.total_orders == 0
    assert MarketDataAuditActor.quote_count == 4
    assert MarketDataAuditActor.book_count >= 1
    assert MarketDataAuditActor.last_bid == Price.from_str("2002.95")
    assert MarketDataAuditActor.last_book_bid == Price.from_str("2000.20")
    assert MarketDataAuditActor.last_book_ask == Price.from_str("2000.40")
    engine.dispose()


def test_importable_controller_creates_strategy_on_start() -> None:
    """
    Test importable controller creates strategy on start.
    """
    StrategyCreatingController.reset()
    ControllerCreatedStrategy.reset()

    engine = BacktestEngine(
        BacktestEngineConfig(
            bypass_logging=True,
            run_analysis=False,
            controller=ImportableControllerConfig(
                controller_path="tests.unit.common.actor:StrategyCreatingController",
                config_path="tests.unit.common.actor:TestControllerConfig",
                config={"actor_id": "Controller-001"},
            ),
        ),
    )

    engine.run()

    assert StrategyCreatingController.started == 1
    assert str(StrategyCreatingController.created_strategy_id) == "ControllerCreatedStrategy-001"
    assert ControllerCreatedStrategy.started == 1
    engine.dispose()


def test_importable_controller_creates_strategy_with_string_id() -> None:
    """
    Test importable controller creates a strategy from a string strategy ID.
    """
    CustomFieldStrategyCreatingController.reset()
    ConfiguredIdProbeStrategy.reset()

    engine = BacktestEngine(
        BacktestEngineConfig(
            bypass_logging=True,
            run_analysis=False,
            controller=ImportableControllerConfig(
                controller_path="tests.unit.common.actor:CustomFieldStrategyCreatingController",
                config_path="tests.unit.common.actor:TestControllerConfig",
                config={"actor_id": "Controller-001"},
            ),
        ),
    )

    engine.run()

    created_strategy_id = CustomFieldStrategyCreatingController.created_strategy_id
    assert str(created_strategy_id) == "ConfiguredIdProbeStrategy-001"
    assert ConfiguredIdProbeStrategy.config_strategy_id == StrategyId(
        "ConfiguredIdProbeStrategy-001",
    )
    assert ConfiguredIdProbeStrategy.started_strategy_id == StrategyId(
        "ConfiguredIdProbeStrategy-001",
    )
    engine.dispose()


def test_importable_controller_create_strategy_with_unsettable_field_raises() -> None:
    """
    Test importable controller surfaces a config field that cannot be set.
    """
    engine = BacktestEngine(
        BacktestEngineConfig(
            bypass_logging=True,
            run_analysis=False,
            controller=ImportableControllerConfig(
                controller_path="tests.unit.common.actor:UnsettableFieldStrategyCreatingController",
                config_path="tests.unit.common.actor:TestControllerConfig",
                config={"actor_id": "Controller-001"},
            ),
        ),
    )

    with pytest.raises(RuntimeError, match="Failed to set attribute log_events"):
        engine.run()

    engine.dispose()


def test_importable_controller_preserves_strategy_start_flag_on_start() -> None:
    """
    Test importable controller preserves strategy start flag on start.
    """
    NonStartingStrategyCreatingController.reset()
    ControllerCreatedStrategy.reset()

    engine = BacktestEngine(
        BacktestEngineConfig(
            bypass_logging=True,
            run_analysis=False,
            controller=ImportableControllerConfig(
                controller_path="tests.unit.common.actor:NonStartingStrategyCreatingController",
                config_path="tests.unit.common.actor:TestControllerConfig",
                config={"actor_id": "Controller-001"},
            ),
        ),
    )

    engine.run()

    assert NonStartingStrategyCreatingController.started == 1
    assert (
        str(NonStartingStrategyCreatingController.created_strategy_id)
        == "ControllerCreatedStrategy-001"
    )
    assert ControllerCreatedStrategy.started == 0
    engine.dispose()


def test_importable_controller_drives_actor_lifecycle_through_id_aliases() -> None:
    """
    Test importable controller drives actor lifecycle through id aliases.
    """
    ActorLifecycleController.reset()
    ControllerCreatedActor.reset()

    engine = BacktestEngine(
        BacktestEngineConfig(
            bypass_logging=True,
            run_analysis=False,
            controller=ImportableControllerConfig(
                controller_path="tests.unit.common.actor:ActorLifecycleController",
                config_path="tests.unit.common.actor:TestControllerConfig",
                config={"actor_id": "Controller-001"},
            ),
        ),
    )

    engine.run()

    assert ActorLifecycleController.steps == [
        "created",
        "started",
        "stopped",
        "self_remove_ignored",
        "removed",
        "controller_stopped",
    ]
    assert str(ActorLifecycleController.created_actor_id) == "ControllerCreatedActor-001"
    assert ControllerCreatedActor.started == 1
    assert ControllerCreatedActor.stopped == 1
    engine.dispose()


def test_importable_controller_drives_strategy_lifecycle() -> None:
    """
    Test importable controller drives strategy lifecycle.
    """
    StrategyLifecycleController.reset()
    ControllerCreatedStrategy.reset()

    engine = BacktestEngine(
        BacktestEngineConfig(
            bypass_logging=True,
            run_analysis=False,
            controller=ImportableControllerConfig(
                controller_path="tests.unit.common.actor:StrategyLifecycleController",
                config_path="tests.unit.common.actor:TestControllerConfig",
                config={"actor_id": "Controller-001"},
            ),
        ),
    )

    engine.run()

    assert StrategyLifecycleController.steps == ["created", "started", "stopped", "removed"]
    assert str(StrategyLifecycleController.created_strategy_id) == "ControllerCreatedStrategy-001"
    assert ControllerCreatedStrategy.started == 1
    assert ControllerCreatedStrategy.stopped == 1
    engine.dispose()


def test_importable_controller_rejects_non_controller_class() -> None:
    """
    Test importable controller rejects non controller class.
    """
    with pytest.raises(RuntimeError, match="must inherit from"):
        BacktestEngine(
            BacktestEngineConfig(
                bypass_logging=True,
                run_analysis=False,
                controller=ImportableControllerConfig(
                    controller_path="tests.unit.common.actor:TestActor",
                    config_path="tests.unit.common.actor:TestControllerConfig",
                    config={"actor_id": "Controller-001"},
                ),
            ),
        )


@pytest.mark.parametrize(
    ("method_name", "target"),
    [
        ("start_actor", ActorId("Actor-001")),
        ("start_actor_from_id", ActorId("Actor-001")),
        ("stop_actor", ActorId("Actor-001")),
        ("stop_actor_from_id", ActorId("Actor-001")),
        ("remove_actor", ActorId("Actor-001")),
        ("remove_actor_from_id", ActorId("Actor-001")),
        ("start_strategy", StrategyId("Strategy-001")),
        ("start_strategy_from_id", StrategyId("Strategy-001")),
        ("stop_strategy", StrategyId("Strategy-001")),
        ("stop_strategy_from_id", StrategyId("Strategy-001")),
        ("market_exit_strategy", StrategyId("Strategy-001")),
        ("market_exit_strategy_from_id", StrategyId("Strategy-001")),
        ("remove_strategy", StrategyId("Strategy-001")),
        ("remove_strategy_from_id", StrategyId("Strategy-001")),
        (
            "create_actor_from_config",
            ImportableActorConfig(
                actor_path="tests.unit.common.actor:ControllerCreatedActor",
                config_path="tests.unit.common.actor:TestControllerConfig",
                config={"actor_id": "ControllerCreatedActor-001"},
            ),
        ),
        (
            "create_strategy_from_config",
            ImportableStrategyConfig(
                strategy_path="tests.unit.common.actor:ControllerCreatedStrategy",
                config_path="tests.unit.common.actor:TestStrategyConfig",
                config={"strategy_id": "ControllerCreatedStrategy-001"},
            ),
        ),
    ],
)
def test_controller_control_methods_require_registration(method_name: str, target: object) -> None:
    """
    Test controller control methods require registration.
    """
    controller = Controller(TestControllerConfig(actor_id=ActorId("Controller-001")))

    with pytest.raises(RuntimeError, match="Controller is not registered with a trader"):
        getattr(controller, method_name)(target)


def test_importable_strategy_routes_synthetic_bars_through_native_twap() -> None:
    """
    Test importable strategy routes synthetic bars through native twap.
    """
    engine = BacktestEngine(BacktestEngineConfig(bypass_logging=True, run_analysis=False))
    instrument = TestInstrumentProvider.btcusdt_binance()
    bar_type = BarType.from_str("BTCUSDT.BINANCE-1-MINUTE-LAST-EXTERNAL")
    algo_id = ExecAlgorithmId("TWAP-SURFACE")
    engine.add_venue(
        venue=Venue("BINANCE"),
        oms_type=OmsType.NETTING,
        account_type=AccountType.CASH,
        starting_balances=[
            Money(10.0, Currency.from_str("BTC")),
            Money(10_000_000.0, USDT),
        ],
        fee_model=MakerTakerFeeModel(
            maker_rate=Decimal(0),
            taker_rate=Decimal(0),
        ),
    )
    engine.add_instrument(instrument)
    engine.add_exec_algorithm(
        TwapAlgorithm(ExecutionAlgorithmConfig(exec_algorithm_id=algo_id)),
    )
    engine.add_strategy_from_config(
        ImportableStrategyConfig(
            strategy_path="strategies.ema_cross_twap:EMACrossTWAP",
            config_path="strategies.ema_cross_twap:EMACrossTWAPConfig",
            config={
                "instrument_id": str(instrument.id),
                "bar_type": str(bar_type),
                "trade_size": "0.010000",
                "fast_ema_period": 2,
                "slow_ema_period": 3,
                "exec_algorithm_id": str(algo_id),
                "twap_horizon_secs": 4.0,
                "twap_interval_secs": 1.0,
            },
        ),
    )

    closes = [
        Decimal("50000.00"),
        Decimal("49950.00"),
        Decimal("50080.00"),
        Decimal("50120.00"),
        Decimal("49800.00"),
        Decimal("49750.00"),
        Decimal("50200.00"),
        Decimal("50300.00"),
    ]

    engine.add_data(_btc_bars(instrument, bar_type, closes))
    engine.run()
    result = engine.get_result()
    orders = engine.cache.orders()
    primary_orders = [order for order in orders if order.is_primary]
    spawned_orders = [order for order in orders if order.is_spawned]
    open_positions = engine.cache.positions_open(instrument_id=instrument.id)

    assert result.iterations == len(closes)
    assert result.elapsed_time_secs == 420.0
    assert len(orders) == 20
    assert len(primary_orders) == 5
    assert len(spawned_orders) == 15
    assert all(order.exec_algorithm_id == algo_id for order in orders)
    assert all(order.status == OrderStatus.FILLED for order in orders)
    assert not engine.cache.orders_open(instrument_id=instrument.id)
    assert len(open_positions) == 1
    assert open_positions[0].quantity.as_decimal() == Decimal("0.010000")
    assert open_positions[0].event_count == 4
    assert not engine.cache.positions_closed(instrument_id=instrument.id)

    for primary in primary_orders:
        children = [
            order for order in spawned_orders if order.exec_spawn_id == primary.client_order_id
        ]
        assert len(children) == 3
        assert all(
            order.quantity.as_decimal() == Decimal("0.002500") for order in [primary, *children]
        )
    engine.dispose()


def test_importable_strategy_routes_orders_through_importable_exec_algorithm() -> None:
    """
    Test importable strategy routes orders through importable exec algorithm.
    """
    RoutedOrderDataActorExecutionAlgorithm.reset_observations()
    engine = BacktestEngine(BacktestEngineConfig(bypass_logging=True, run_analysis=False))
    instrument = TestInstrumentProvider.ethusdt_binance()
    algo_id = ExecAlgorithmId("PY-ROUTE")
    engine.add_venue(
        venue=Venue("BINANCE"),
        oms_type=OmsType.NETTING,
        account_type=AccountType.MARGIN,
        starting_balances=[Money(1_000_000.0, USDT)],
        base_currency=USDT,
        fee_model=MakerTakerFeeModel(
            maker_rate=Decimal(0),
            taker_rate=Decimal(0),
        ),
    )
    engine.add_instrument(instrument)
    engine.add_exec_algorithm_from_config(
        ImportableExecutionAlgorithmConfig(
            exec_algorithm_path="strategies.backtest_surface:RoutedOrderDataActorExecutionAlgorithm",
            config_path="strategies.backtest_surface:RoutedOrderExecutionAlgorithmConfig",
            config={
                "exec_algorithm_id": str(algo_id),
                "log_events": False,
                "log_commands": False,
            },
        ),
    )
    engine.add_strategy_from_config(
        ImportableStrategyConfig(
            strategy_path="strategies.backtest_surface:RoutedOrderProbe",
            config_path="strategies.backtest_surface:RoutedOrderProbeConfig",
            config={
                "instrument_id": str(instrument.id),
                "trade_size": "0.10000",
                "exec_algorithm_id": str(algo_id),
            },
        ),
    )

    engine.add_data(_crypto_quotes(instrument, count=3, mid_start=Decimal("2000.00")))
    engine.run()
    result = engine.get_result()
    orders = engine.cache.orders()

    assert result.iterations == 3
    assert result.total_orders == 1
    assert orders[0].exec_algorithm_id == algo_id
    assert orders[0].status == OrderStatus.INITIALIZED
    assert RoutedOrderDataActorExecutionAlgorithm.received_client_order_ids == [
        str(orders[0].client_order_id),
    ]
    assert RoutedOrderDataActorExecutionAlgorithm.received_exec_algorithm_ids == [algo_id]
    assert RoutedOrderDataActorExecutionAlgorithm.signal_values == [str(orders[0].client_order_id)]
    engine.dispose()


def test_importable_strategy_routes_orders_through_importable_execution_algorithm() -> None:
    """
    Test importable strategy routes orders through importable execution algorithm.
    """
    RoutedOrderExecutionAlgorithm.reset_observations()
    engine = BacktestEngine(BacktestEngineConfig(bypass_logging=True, run_analysis=False))
    instrument = TestInstrumentProvider.ethusdt_binance()
    algo_id = ExecAlgorithmId("PY-EXEC-ROUTE")
    engine.add_venue(
        venue=Venue("BINANCE"),
        oms_type=OmsType.NETTING,
        account_type=AccountType.MARGIN,
        starting_balances=[Money(1_000_000.0, USDT)],
        base_currency=USDT,
        fee_model=MakerTakerFeeModel(
            maker_rate=Decimal(0),
            taker_rate=Decimal(0),
        ),
    )
    engine.add_instrument(instrument)
    engine.add_exec_algorithm_from_config(
        ImportableExecutionAlgorithmConfig(
            exec_algorithm_path="strategies.backtest_surface:RoutedOrderExecutionAlgorithm",
            config_path="strategies.backtest_surface:RoutedOrderExecutionAlgorithmConfig",
            config={
                "exec_algorithm_id": str(algo_id),
                "log_events": False,
                "log_commands": False,
            },
        ),
    )
    engine.add_strategy_from_config(
        ImportableStrategyConfig(
            strategy_path="strategies.backtest_surface:RoutedOrderProbe",
            config_path="strategies.backtest_surface:RoutedOrderProbeConfig",
            config={
                "instrument_id": str(instrument.id),
                "trade_size": "0.10000",
                "exec_algorithm_id": str(algo_id),
            },
        ),
    )

    engine.add_data(_crypto_quotes(instrument, count=3, mid_start=Decimal("2000.00")))
    engine.run()
    result = engine.get_result()
    orders = engine.cache.orders()

    assert result.iterations == 3
    assert result.total_orders == 1
    assert orders[0].exec_algorithm_id == algo_id
    assert orders[0].status == OrderStatus.INITIALIZED
    assert RoutedOrderExecutionAlgorithm.received_client_order_ids == [
        str(orders[0].client_order_id),
    ]
    assert RoutedOrderExecutionAlgorithm.received_exec_algorithm_ids == [algo_id]
    assert RoutedOrderExecutionAlgorithm.cache_instrument_ids == [str(instrument.id)]
    assert RoutedOrderExecutionAlgorithm.greeks_types == ["GreeksCalculator"]
    assert RoutedOrderExecutionAlgorithm.portfolio_initialized == [False]
    assert RoutedOrderExecutionAlgorithm.running_states == [True]
    assert RoutedOrderExecutionAlgorithm.signal_counts_after_unsubscribe == [1]
    assert RoutedOrderExecutionAlgorithm.signal_values == [str(orders[0].client_order_id)]
    engine.dispose()


def test_execution_algorithm_spawn_reuses_cached_primary_order_state() -> None:
    """
    Test execution algorithm spawn reuses cached primary order state.
    """
    DoubleSpawnExecutionAlgorithm.reset_observations()
    engine = BacktestEngine(BacktestEngineConfig(bypass_logging=True, run_analysis=False))
    instrument = TestInstrumentProvider.ethusdt_binance()
    algo_id = ExecAlgorithmId("PY-EXEC-SPAWN")
    engine.add_venue(
        venue=Venue("BINANCE"),
        oms_type=OmsType.NETTING,
        account_type=AccountType.MARGIN,
        starting_balances=[Money(1_000_000.0, USDT)],
        base_currency=USDT,
        fee_model=MakerTakerFeeModel(
            maker_rate=Decimal(0),
            taker_rate=Decimal(0),
        ),
    )
    engine.add_instrument(instrument)
    engine.add_exec_algorithm_from_config(
        ImportableExecutionAlgorithmConfig(
            exec_algorithm_path="strategies.backtest_surface:DoubleSpawnExecutionAlgorithm",
            config_path="strategies.backtest_surface:RoutedOrderExecutionAlgorithmConfig",
            config={
                "exec_algorithm_id": str(algo_id),
                "log_events": False,
                "log_commands": False,
            },
        ),
    )
    engine.add_strategy_from_config(
        ImportableStrategyConfig(
            strategy_path="strategies.backtest_surface:RoutedOrderProbe",
            config_path="strategies.backtest_surface:RoutedOrderProbeConfig",
            config={
                "instrument_id": str(instrument.id),
                "trade_size": "0.10000",
                "exec_algorithm_id": str(algo_id),
            },
        ),
    )

    engine.add_data(_crypto_quotes(instrument, count=3, mid_start=Decimal("2000.00")))
    engine.run()

    assert DoubleSpawnExecutionAlgorithm.cached_primary_quantities == [Decimal("0.05000")]
    assert DoubleSpawnExecutionAlgorithm.spawned_exec_algorithm_ids == [algo_id, algo_id]
    engine.dispose()


def test_execution_algorithm_spawn_rejects_quantity_above_primary_leaves_qty() -> None:
    """
    Test execution algorithm spawn rejects quantity above primary leaves qty.
    """
    OversizedSpawnExecutionAlgorithm.reset_observations()
    engine = BacktestEngine(BacktestEngineConfig(bypass_logging=True, run_analysis=False))
    instrument = TestInstrumentProvider.ethusdt_binance()
    algo_id = ExecAlgorithmId("PY-EXEC-SPAWN-REJECT")
    engine.add_venue(
        venue=Venue("BINANCE"),
        oms_type=OmsType.NETTING,
        account_type=AccountType.MARGIN,
        starting_balances=[Money(1_000_000.0, USDT)],
        base_currency=USDT,
        fee_model=MakerTakerFeeModel(
            maker_rate=Decimal(0),
            taker_rate=Decimal(0),
        ),
    )
    engine.add_instrument(instrument)
    engine.add_exec_algorithm_from_config(
        ImportableExecutionAlgorithmConfig(
            exec_algorithm_path="strategies.backtest_surface:OversizedSpawnExecutionAlgorithm",
            config_path="strategies.backtest_surface:RoutedOrderExecutionAlgorithmConfig",
            config={
                "exec_algorithm_id": str(algo_id),
                "log_events": False,
                "log_commands": False,
            },
        ),
    )
    engine.add_strategy_from_config(
        ImportableStrategyConfig(
            strategy_path="strategies.backtest_surface:RoutedOrderProbe",
            config_path="strategies.backtest_surface:RoutedOrderProbeConfig",
            config={
                "instrument_id": str(instrument.id),
                "trade_size": "0.10000",
                "exec_algorithm_id": str(algo_id),
            },
        ),
    )

    engine.add_data(_crypto_quotes(instrument, count=3, mid_start=Decimal("2000.00")))
    engine.run()

    assert OversizedSpawnExecutionAlgorithm.error_messages == [
        "Spawn quantity 0.11000 exceeds primary leaves_qty 0.10000",
    ]
    engine.dispose()


def test_run_window_uses_inclusive_bounds_after_clear_data() -> None:
    """
    Test run window uses inclusive bounds after clear data.
    """
    engine = BacktestEngine(BacktestEngineConfig(bypass_logging=True, run_analysis=False))
    instrument = TestInstrumentProvider.ethusdt_binance()
    engine.add_venue(
        venue=Venue("BINANCE"),
        oms_type=OmsType.NETTING,
        account_type=AccountType.MARGIN,
        starting_balances=[Money(1_000_000.0, USDT)],
        base_currency=USDT,
        fee_model=MakerTakerFeeModel(
            maker_rate=Decimal(0),
            taker_rate=Decimal(0),
        ),
    )
    engine.add_instrument(instrument)
    quotes = _crypto_quotes(instrument, count=10, mid_start=Decimal("2000.00"))
    engine.add_data(quotes[:5])
    engine.clear_data()
    engine.add_data(quotes)

    engine.run(
        start=quotes[2].ts_event,
        end=quotes[5].ts_event,
        run_config_id="windowed-replay",
    )
    result = engine.get_result()

    assert engine.run_config_id == "windowed-replay"
    assert engine.iteration == 4
    assert engine.backtest_start == quotes[2].ts_event
    assert engine.backtest_end == quotes[5].ts_event
    assert result.iterations == 4
    assert result.total_orders == 0
    engine.dispose()


def test_importable_strategy_processes_bars_trades_and_reference_data() -> None:
    """
    Test importable strategy processes bars trades and reference data.
    """
    instrument = TestInstrumentProvider.audusd_sim()

    bar_type = BarType(
        instrument.id,
        BarSpecification(1, BarAggregation.MINUTE, PriceType.LAST),
        AggregationSource.EXTERNAL,
    )

    engine = _signal_harvest_engine(instrument, bar_type)

    engine.add_data(_reference_data(instrument))
    engine.add_data(_audusd_trades(instrument, count=6))
    engine.add_data(_audusd_bars(instrument, bar_type, count=14))
    engine.run()
    result = engine.get_result()

    assert result.iterations == 25
    assert result.total_orders >= 3
    assert result.total_positions >= 1
    assert result.summary["positions.open"] == "0"
    engine.dispose()


@pytest.mark.parametrize("book_type", [BookType.L1_MBP, BookType.L2_MBP])
def test_replay_keeps_reference_bars_separate_from_cached_updates(book_type: BookType) -> None:
    """
    Replay different price sources independently at the same timestamp.
    """
    instrument = TestInstrumentProvider.audusd_sim()

    sources = (
        (PriceType.LAST, "0.70000", "100"),
        (PriceType.MARK, "0.70010", "0"),
        (PriceType.INDEX, "0.70020", "0"),
    )

    if book_type == BookType.L2_MBP:
        sources = sources[-1:]

    bars = []
    stamp = 1_600_000_010_000_000_000

    for source, close, volume in sources:
        bar_type = BarType(
            instrument.id,
            BarSpecification(1, BarAggregation.MINUTE, source),
            AggregationSource.EXTERNAL,
        )

        price = Price.from_str(close)
        bars.append(
            Bar(bar_type, price, price, price, price, Quantity.from_str(volume), stamp, stamp),
        )

    engine = BacktestEngine(BacktestEngineConfig())
    engine.add_venue(
        venue=instrument.id.venue,
        oms_type=OmsType.NETTING,
        account_type=AccountType.MARGIN,
        starting_balances=[Money.from_str("100000 USD")],
        fee_model=MakerTakerFeeModel(maker_rate=Decimal(0), taker_rate=Decimal(0)),
        book_type=book_type,
        bar_execution=True,
    )
    engine.add_instrument(instrument)
    engine.add_data(
        [*bars, IndexPriceUpdate(instrument.id, Price.from_str("0.70030"), stamp + 1, stamp + 1)],
    )
    engine.run()
    for bar in bars:
        assert engine.cache.bar(bar.bar_type) == bar
    assert engine.cache.price(instrument.id, PriceType.INDEX) == Price.from_str("0.70030")
    assert engine.cache.index_price(instrument.id).value == Price.from_str("0.70030")
    engine.dispose()


@pytest.mark.parametrize("shutdown_on_error", [False, True], ids=["continue", "shutdown"])
def test_strategy_callback_shutdown_reason(shutdown_on_error: bool) -> None:
    """
    Report the callback traceback on shutdown with logging bypassed.
    """
    instrument = TestInstrumentProvider.audusd_sim()

    bar_type = BarType(
        instrument.id,
        BarSpecification(1, BarAggregation.MINUTE, PriceType.LAST),
        AggregationSource.EXTERNAL,
    )

    bars = _audusd_bars(instrument, bar_type, count=6)
    seen = []

    class RaisingStrategy(Strategy):
        def on_start(self) -> None:
            self.subscribe_bars(bar_type)

        def on_bar(self, bar: Bar) -> None:
            seen.append(bar.ts_init)
            if bar.ts_init == bars[2].ts_init:
                raise RuntimeError("strategy hook failed")

    engine = BacktestEngine(
        BacktestEngineConfig(
            bypass_logging=True,
            run_analysis=False,
            shutdown_on_error=shutdown_on_error,
        ),
    )

    try:
        engine.add_venue(
            venue=instrument.id.venue,
            oms_type=OmsType.NETTING,
            account_type=AccountType.MARGIN,
            starting_balances=[Money(1_000_000.0, USD)],
            base_currency=USD,
            fee_model=MakerTakerFeeModel(maker_rate=Decimal(0), taker_rate=Decimal(0)),
        )
        engine.add_instrument(instrument)
        strategy = RaisingStrategy()
        engine.add_strategy(strategy)
        engine.add_data(bars)
        engine.run()

        result = engine.get_result()
        expected_bars = bars[:3] if shutdown_on_error else bars
        assert seen == [bar.ts_init for bar in expected_bars]
        assert result.iterations == len(expected_bars)
        if shutdown_on_error:
            reason = result.summary["shutdown.reason"]
            assert "Python on_bar failed:\nTraceback (most recent call last):" in reason
            assert reason.rstrip().endswith("RuntimeError: strategy hook failed")
        else:
            assert "shutdown.reason" not in result.summary

        engine.reset()
        assert "shutdown.reason" not in engine.get_result().summary
    finally:
        engine.dispose()


def test_importable_strategy_reruns_after_reset_and_report_generation() -> None:
    """
    Test importable strategy reruns after reset and report generation.
    """
    instrument = TestInstrumentProvider.audusd_sim()

    bar_type = BarType(
        instrument.id,
        BarSpecification(1, BarAggregation.MINUTE, PriceType.LAST),
        AggregationSource.EXTERNAL,
    )

    engine = _signal_harvest_engine(instrument, bar_type)
    engine.add_data(_reference_data(instrument))
    engine.add_data(_audusd_trades(instrument, count=6))
    engine.add_data(_audusd_bars(instrument, bar_type, count=14))

    engine.run()
    first = engine.get_result()
    orders = engine.generate_orders_report()
    order_fills = engine.generate_order_fills_report()
    fills = engine.generate_fills_report()
    positions = engine.generate_positions_report()
    account = engine.generate_account_report(venue=Venue("SIM"))

    assert len(orders) == first.total_orders
    assert len(order_fills) >= 1
    assert len(fills) >= 1
    assert len(positions) >= 1
    assert len(account) >= 1

    engine.reset()
    engine.change_fill_model(
        Venue("SIM"),
        BestPriceFillModel(prob_fill_on_limit=1.0, prob_slippage=0.0),
    )
    engine.run()
    second = engine.get_result()

    assert second.iterations == first.iterations
    assert second.total_orders == first.total_orders
    assert second.total_positions == first.total_positions
    assert second.summary["positions.open"] == "0"
    engine.dispose()


def test_importable_strategy_runs_from_l2_book_deltas(monkeypatch: pytest.MonkeyPatch) -> None:
    """
    Test importable strategy consumes L2 deltas and interval books.
    """
    book_sequences = []
    on_book = BookChurn.on_book

    def record_book(strategy: BookChurn, book: OrderBook) -> None:
        on_book(strategy, book)
        book_sequences.append(book.sequence)

    monkeypatch.setattr(BookChurn, "on_book", record_book)

    engine = BacktestEngine(
        BacktestEngineConfig(
            bypass_logging=True,
            run_analysis=False,
            risk_engine=RiskEngineConfig(bypass=True),
        ),
    )

    instrument = TestInstrumentProvider.ethusdt_binance()
    engine.add_venue(
        venue=Venue("BINANCE"),
        oms_type=OmsType.NETTING,
        account_type=AccountType.MARGIN,
        starting_balances=[Money(1_000_000.0, USDT)],
        base_currency=USDT,
        book_type=BookType.L2_MBP,
        fill_model=BestPriceFillModel(prob_fill_on_limit=1.0, prob_slippage=0.0),
        fee_model=MakerTakerFeeModel(
            maker_rate=Decimal(0),
            taker_rate=Decimal(0),
        ),
    )
    engine.add_instrument(instrument)
    engine.add_strategy_from_config(
        ImportableStrategyConfig(
            strategy_path="strategies.backtest_surface:BookChurn",
            config_path="strategies.backtest_surface:BookChurnConfig",
            config={
                "instrument_id": str(instrument.id),
                "trade_size": "0.10000",
            },
        ),
    )

    engine.add_data(_book_deltas(instrument))
    engine.run()
    result = engine.get_result()

    assert result.iterations == 5
    assert book_sequences == [6, 8, 10]
    assert result.total_orders >= 3
    assert result.total_positions >= 1
    assert result.summary["orders.open"] == "0"
    engine.dispose()


def test_streaming_run_keeps_strategy_state_across_batches() -> None:
    """
    Test streaming run keeps strategy state across batches.
    """
    engine = BacktestEngine(BacktestEngineConfig(bypass_logging=True, run_analysis=False))
    instrument = TestInstrumentProvider.audusd_sim()
    engine.add_venue(
        venue=Venue("SIM"),
        oms_type=OmsType.NETTING,
        account_type=AccountType.MARGIN,
        starting_balances=[Money(1_000_000.0, USD)],
        base_currency=USD,
        fill_model=BestPriceFillModel(prob_fill_on_limit=1.0, prob_slippage=0.0),
        fee_model=MakerTakerFeeModel(
            maker_rate=Decimal(0),
            taker_rate=Decimal(0),
        ),
    )
    engine.add_instrument(instrument)
    engine.add_strategy_from_config(
        ImportableStrategyConfig(
            strategy_path="strategies.backtest_surface:StreamingWhipsaw",
            config_path="strategies.backtest_surface:StreamingWhipsawConfig",
            config={
                "instrument_id": str(instrument.id),
                "trade_size": "100000",
            },
        ),
    )

    quotes = _audusd_quotes(instrument, count=10)
    engine.add_data(quotes[:5])
    engine.run(streaming=True)
    engine.clear_data()
    engine.add_data(quotes[5:])
    engine.run(streaming=False)
    result = engine.get_result()

    assert result.iterations == 10
    assert result.total_orders == 4
    assert result.total_positions == 2
    assert result.summary["positions.open"] == "0"
    engine.dispose()


def test_strategy_instance_retains_config_object() -> None:
    """
    Test strategy instance retains config object.
    """
    instrument = TestInstrumentProvider.audusd_sim()
    config = StreamingWhipsawConfig(instrument_id=str(instrument.id), trade_size="100000")

    strategy = StreamingWhipsaw(config)

    assert strategy.config is config
    assert strategy.config.instrument_id == str(instrument.id)
    assert strategy.config.trade_size == "100000"


def test_actor_instance_retains_config_object() -> None:
    """
    Test actor instance retains config object.
    """
    instrument = TestInstrumentProvider.ethusdt_binance()
    config = MarketDataAuditActorConfig(instrument_id=str(instrument.id), log_events=False)

    actor = MarketDataAuditActor(config)

    assert actor.config is config
    assert actor.config.instrument_id == str(instrument.id)


def test_add_actor_with_constructed_instance_consumes_quotes() -> None:
    """
    Test add actor with constructed instance consumes quotes.
    """
    MarketDataAuditActor.reset_observations()
    engine = BacktestEngine(BacktestEngineConfig(bypass_logging=True, run_analysis=False))
    instrument = TestInstrumentProvider.ethusdt_binance()
    engine.add_venue(
        venue=Venue("BINANCE"),
        oms_type=OmsType.NETTING,
        account_type=AccountType.MARGIN,
        starting_balances=[Money(1_000_000.0, USDT)],
        base_currency=USDT,
        book_type=BookType.L2_MBP,
        fee_model=MakerTakerFeeModel(
            maker_rate=Decimal(0),
            taker_rate=Decimal(0),
        ),
    )
    engine.add_instrument(instrument)

    config = MarketDataAuditActorConfig(instrument_id=str(instrument.id), log_events=False)
    actor = MarketDataAuditActor(config)
    engine.add_actor(actor)

    data = []
    data.extend(_crypto_quotes(instrument, count=4, mid_start=Decimal("2000.00")))
    data.extend(_book_snapshot_deltas(instrument, count=4))
    engine.add_data(data)
    engine.run()
    result = engine.get_result()

    assert result.iterations == 8
    assert result.total_orders == 0
    assert MarketDataAuditActor.quote_count == 4
    assert MarketDataAuditActor.book_count >= 1
    engine.dispose()


@pytest.mark.parametrize(
    ("taker_rate", "ask_size", "rejected_total"),
    [
        (Decimal(0), 250, r"-21\.50"),
        (Decimal("0.0001"), 2500, r"-24\.00"),
    ],
    ids=["slippage", "commission"],
)
def test_run_raises_when_fill_cost_exceeds_cash_balance(
    taker_rate: Decimal,
    ask_size: int,
    rejected_total: str,
) -> None:
    """
    Test a fill the cash account cannot pay for fails the run.
    """
    engine = BacktestEngine(BacktestEngineConfig(bypass_logging=True, run_analysis=False))
    instrument = TestInstrumentProvider.aapl_equity()
    engine.add_venue(
        venue=Venue("XNAS"),
        oms_type=OmsType.NETTING,
        account_type=AccountType.CASH,
        starting_balances=[Money(250_001.0, USD)],
        fee_model=MakerTakerFeeModel(maker_rate=taker_rate, taker_rate=taker_rate),
    )
    engine.add_instrument(instrument)
    engine.add_strategy(
        StreamingWhipsaw(
            StreamingWhipsawConfig(instrument_id=str(instrument.id), trade_size="2500"),
        ),
    )
    engine.add_data(
        [
            QuoteTick(
                instrument_id=instrument.id,
                bid_price=Price.from_str("99.99"),
                ask_price=Price.from_str("100.00"),
                bid_size=Quantity.from_int(ask_size),
                ask_size=Quantity.from_int(ask_size),
                ts_event=0,
                ts_init=0,
            ),
        ],
    )

    with pytest.raises(
        RuntimeError,
        match=rf"balance would become negative: {rejected_total} USD",
    ):
        engine.run()

    engine.dispose()


def test_add_strategy_with_constructed_instance_submits_orders() -> None:
    """
    Test add strategy with constructed instance submits orders.
    """
    engine = BacktestEngine(BacktestEngineConfig(bypass_logging=True, run_analysis=False))
    instrument = TestInstrumentProvider.audusd_sim()
    engine.add_venue(
        venue=Venue("SIM"),
        oms_type=OmsType.NETTING,
        account_type=AccountType.MARGIN,
        starting_balances=[Money(1_000_000.0, USD)],
        base_currency=USD,
        fill_model=BestPriceFillModel(prob_fill_on_limit=1.0, prob_slippage=0.0),
        fee_model=MakerTakerFeeModel(
            maker_rate=Decimal(0),
            taker_rate=Decimal(0),
        ),
    )
    engine.add_instrument(instrument)

    config = StreamingWhipsawConfig(instrument_id=str(instrument.id), trade_size="100000")
    strategy = StreamingWhipsaw(config)
    engine.add_strategy(strategy)

    engine.add_data(_audusd_quotes(instrument, count=10))
    engine.run()
    result = engine.get_result()

    assert result.iterations == 10
    assert result.total_orders == 4
    assert result.total_positions == 2
    engine.dispose()


def test_add_exec_algorithm_and_strategy_instances_route_orders() -> None:
    """
    Test add exec algorithm and strategy instances route orders.
    """
    RoutedOrderDataActorExecutionAlgorithm.reset_observations()
    engine = BacktestEngine(BacktestEngineConfig(bypass_logging=True, run_analysis=False))
    instrument = TestInstrumentProvider.ethusdt_binance()
    algo_id = ExecAlgorithmId("PY-ROUTE-INSTANCE")
    engine.add_venue(
        venue=Venue("BINANCE"),
        oms_type=OmsType.NETTING,
        account_type=AccountType.MARGIN,
        starting_balances=[Money(1_000_000.0, USDT)],
        base_currency=USDT,
        fee_model=MakerTakerFeeModel(
            maker_rate=Decimal(0),
            taker_rate=Decimal(0),
        ),
    )
    engine.add_instrument(instrument)

    algo = RoutedOrderDataActorExecutionAlgorithm(
        RoutedOrderExecutionAlgorithmConfig(
            exec_algorithm_id=str(algo_id),
            log_events=False,
            log_commands=False,
        ),
    )

    engine.add_exec_algorithm(algo)

    probe = RoutedOrderProbe(
        RoutedOrderProbeConfig(
            instrument_id=str(instrument.id),
            trade_size="0.10000",
            exec_algorithm_id=str(algo_id),
        ),
    )

    engine.add_strategy(probe)

    engine.add_data(_crypto_quotes(instrument, count=3, mid_start=Decimal("2000.00")))
    engine.run()
    result = engine.get_result()
    orders = engine.cache.orders()

    assert result.iterations == 3
    assert result.total_orders == 1
    assert orders[0].exec_algorithm_id == algo_id
    assert RoutedOrderDataActorExecutionAlgorithm.received_exec_algorithm_ids == [algo_id]
    engine.dispose()


def test_add_actors_registers_multiple_constructed_instances() -> None:
    """
    Test add actors registers multiple constructed instances.
    """
    MarketDataAuditActor.reset_observations()
    engine = BacktestEngine(BacktestEngineConfig(bypass_logging=True, run_analysis=False))
    instrument = TestInstrumentProvider.ethusdt_binance()
    engine.add_venue(
        venue=Venue("BINANCE"),
        oms_type=OmsType.NETTING,
        account_type=AccountType.MARGIN,
        starting_balances=[Money(1_000_000.0, USDT)],
        base_currency=USDT,
        book_type=BookType.L2_MBP,
        fee_model=MakerTakerFeeModel(
            maker_rate=Decimal(0),
            taker_rate=Decimal(0),
        ),
    )
    engine.add_instrument(instrument)

    engine.add_actors(
        [
            MarketDataAuditActor(
                MarketDataAuditActorConfig(
                    instrument_id=str(instrument.id),
                    actor_id=ActorId("AUDIT-A"),
                    log_events=False,
                ),
            ),
            MarketDataAuditActor(
                MarketDataAuditActorConfig(
                    instrument_id=str(instrument.id),
                    actor_id=ActorId("AUDIT-B"),
                    log_events=False,
                ),
            ),
        ],
    )

    data = []
    data.extend(_crypto_quotes(instrument, count=4, mid_start=Decimal("2000.00")))
    data.extend(_book_snapshot_deltas(instrument, count=4))
    engine.add_data(data)
    engine.run()
    result = engine.get_result()

    assert result.iterations == 8
    # Both registered actors count all 4 quotes (4 x 2)
    assert MarketDataAuditActor.quote_count == 8
    engine.dispose()


def _signal_harvest_engine(instrument: object, bar_type: BarType) -> BacktestEngine:
    engine = BacktestEngine(BacktestEngineConfig(bypass_logging=True, run_analysis=False))
    engine.add_venue(
        venue=Venue("SIM"),
        oms_type=OmsType.NETTING,
        account_type=AccountType.MARGIN,
        starting_balances=[Money(1_000_000.0, USD)],
        base_currency=USD,
        fill_model=OneTickSlippageFillModel(prob_fill_on_limit=1.0, prob_slippage=1.0),
        fee_model=MakerTakerFeeModel(
            maker_rate=Decimal(0),
            taker_rate=Decimal(0),
        ),
    )
    engine.add_instrument(instrument)
    engine.add_strategy_from_config(
        ImportableStrategyConfig(
            strategy_path="strategies.backtest_surface:SignalHarvest",
            config_path="strategies.backtest_surface:SignalHarvestConfig",
            config={
                "instrument_id": str(instrument.id),
                "bar_type": str(bar_type),
                "trade_size": "100000",
            },
        ),
    )
    return engine


def _crypto_quotes(
    instrument: object,
    count: int,
    mid_start: Decimal,
    mid_step: Decimal = Decimal("1.00"),
) -> list[QuoteTick]:
    base_ns = 1_600_000_000_000_000_000
    quotes = []

    for i in range(count):
        mid = mid_start + (mid_step * i)
        quotes.append(
            QuoteTick(
                instrument_id=instrument.id,
                bid_price=Price.from_decimal_dp(mid - Decimal("0.05"), instrument.price_precision),
                ask_price=Price.from_decimal_dp(mid + Decimal("0.05"), instrument.price_precision),
                bid_size=Quantity.from_decimal_dp(Decimal(10), instrument.size_precision),
                ask_size=Quantity.from_decimal_dp(Decimal(10), instrument.size_precision),
                ts_event=base_ns + (i * 1_000_000_000),
                ts_init=base_ns + (i * 1_000_000_000),
            ),
        )
    return quotes


def _audusd_quotes(instrument: object, count: int) -> list[QuoteTick]:
    base_ns = 1_600_000_100_000_000_000
    quotes = []

    for i in range(count):
        bid = Decimal("0.70000") + (Decimal(i % 4) * Decimal("0.00010"))
        quotes.append(
            QuoteTick(
                instrument_id=instrument.id,
                bid_price=Price.from_decimal_dp(bid, instrument.price_precision),
                ask_price=Price.from_decimal_dp(
                    bid + Decimal("0.00020"),
                    instrument.price_precision,
                ),
                bid_size=Quantity.from_int(1_000_000),
                ask_size=Quantity.from_int(1_000_000),
                ts_event=base_ns + (i * 1_000_000_000),
                ts_init=base_ns + (i * 1_000_000_000),
            ),
        )
    return quotes


def _crypto_whipsaw_quotes(instrument: object, count: int) -> list[QuoteTick]:
    base_ns = 1_600_000_200_000_000_000
    quotes = []

    for i in range(count):
        mid = Decimal("2000.00") + (Decimal((i % 10) - 5) * Decimal(2))
        quotes.append(
            QuoteTick(
                instrument_id=instrument.id,
                bid_price=Price.from_decimal_dp(mid - Decimal("0.05"), instrument.price_precision),
                ask_price=Price.from_decimal_dp(mid + Decimal("0.05"), instrument.price_precision),
                bid_size=Quantity.from_decimal_dp(10, instrument.size_precision),
                ask_size=Quantity.from_decimal_dp(10, instrument.size_precision),
                ts_event=base_ns + (i * 1_000_000_000),
                ts_init=base_ns + (i * 1_000_000_000),
            ),
        )
    return quotes


def _audusd_bars(instrument: object, bar_type: BarType, count: int) -> list[Bar]:
    base_ns = 1_600_000_010_000_000_000
    bars = []

    for i in range(count):
        close = Decimal("0.70000") + (Decimal(i) * Decimal("0.00008"))
        bars.append(
            Bar(
                bar_type=bar_type,
                open=Price.from_decimal_dp(close - Decimal("0.00003"), instrument.price_precision),
                high=Price.from_decimal_dp(close + Decimal("0.00020"), instrument.price_precision),
                low=Price.from_decimal_dp(close - Decimal("0.00012"), instrument.price_precision),
                close=Price.from_decimal_dp(close, instrument.price_precision),
                volume=Quantity.from_int(1_000_000),
                ts_event=base_ns + (i * 60_000_000_000),
                ts_init=base_ns + (i * 60_000_000_000),
            ),
        )
    return bars


def _btc_bars(instrument: object, bar_type: BarType, closes: list[Decimal]) -> list[Bar]:
    base_ns = 1_600_000_020_000_000_000
    bars = []
    for i, close in enumerate(closes):
        bars.append(
            Bar(
                bar_type=bar_type,
                open=Price.from_decimal_dp(close - Decimal("10.00"), instrument.price_precision),
                high=Price.from_decimal_dp(close + Decimal("40.00"), instrument.price_precision),
                low=Price.from_decimal_dp(close - Decimal("40.00"), instrument.price_precision),
                close=Price.from_decimal_dp(close, instrument.price_precision),
                volume=Quantity.from_decimal_dp(Decimal("5.000000"), instrument.size_precision),
                ts_event=base_ns + (i * 60_000_000_000),
                ts_init=base_ns + (i * 60_000_000_000),
            ),
        )
    return bars


def _audusd_trades(instrument: object, count: int) -> list[TradeTick]:
    base_ns = 1_600_000_005_000_000_000
    trades = []

    for i in range(count):
        price = Decimal("0.70000") + (Decimal(i) * Decimal("0.00005"))
        trades.append(
            TradeTick(
                instrument_id=instrument.id,
                price=Price.from_decimal_dp(price, instrument.price_precision),
                size=Quantity.from_int(100_000),
                aggressor_side=AggressorSide.BUY if i % 2 == 0 else AggressorSide.SELL,
                trade_id=TradeId(f"T-{i}"),
                ts_event=base_ns + (i * 1_000_000_000),
                ts_init=base_ns + (i * 1_000_000_000),
            ),
        )
    return trades


def _reference_data(instrument: object) -> list:
    base_ns = 1_600_000_000_000_000_000
    price = Price.from_str("0.70000")

    return [
        InstrumentStatus(instrument.id, MarketStatusAction.TRADING, base_ns, base_ns),
        MarkPriceUpdate(instrument.id, price, base_ns + 1, base_ns + 1),
        IndexPriceUpdate(instrument.id, price, base_ns + 2, base_ns + 2),
        FundingRateUpdate(instrument.id, Decimal("0.0001"), base_ns + 3, base_ns + 3),
        InstrumentClose(
            instrument_id=instrument.id,
            close_price=price,
            close_type=InstrumentCloseType.END_OF_SESSION,
            ts_event=base_ns + 4,
            ts_init=base_ns + 4,
        ),
    ]


def _book_deltas(instrument: object) -> list[OrderBookDeltas]:
    base_ns = 1_600_000_000_000_000_000
    batches = []

    for i in range(5):
        bid = Decimal("1999.90") + (Decimal(i) * Decimal("0.10"))
        ask = Decimal("2000.10") + (Decimal(i) * Decimal("0.10"))
        ts = base_ns + (i * 1_000_000_000)
        batches.append(
            OrderBookDeltas(
                instrument_id=instrument.id,
                deltas=[
                    OrderBookDelta(
                        instrument.id,
                        BookAction.ADD if i == 0 else BookAction.UPDATE,
                        BookOrder(
                            OrderSide.BUY,
                            Price.from_decimal_dp(bid, instrument.price_precision),
                            Quantity.from_decimal_dp(Decimal(10), instrument.size_precision),
                            1,
                        ),
                        0,
                        (i * 2) + 1,
                        ts,
                        ts,
                    ),
                    OrderBookDelta(
                        instrument.id,
                        BookAction.ADD if i == 0 else BookAction.UPDATE,
                        BookOrder(
                            OrderSide.SELL,
                            Price.from_decimal_dp(ask, instrument.price_precision),
                            Quantity.from_decimal_dp(Decimal(10), instrument.size_precision),
                            2,
                        ),
                        0,
                        (i * 2) + 2,
                        ts,
                        ts,
                    ),
                ],
            ),
        )
    return batches


def _book_depths(instrument: object, count: int) -> list[OrderBookDepth]:
    base_ns = 1_600_000_150_000_000_000
    depths = []

    for i in range(count):
        top_bid = Decimal("1999.90") + (Decimal(i) * Decimal("0.10"))
        top_ask = Decimal("2000.10") + (Decimal(i) * Decimal("0.10"))
        bids = []
        asks = []

        for level in range(10):
            offset = Decimal(level) * Decimal("0.01")
            size = Decimal(10 + level)
            bids.append(
                BookOrder(
                    OrderSide.BUY,
                    Price.from_decimal_dp(top_bid - offset, instrument.price_precision),
                    Quantity.from_decimal_dp(size, instrument.size_precision),
                    level + 1,
                ),
            )
            asks.append(
                BookOrder(
                    OrderSide.SELL,
                    Price.from_decimal_dp(top_ask + offset, instrument.price_precision),
                    Quantity.from_decimal_dp(size, instrument.size_precision),
                    level + 11,
                ),
            )

        ts = base_ns + (i * 1_000_000_000)
        depths.append(
            OrderBookDepth(
                instrument_id=instrument.id,
                bids=bids,
                asks=asks,
                bid_counts=[1] * 10,
                ask_counts=[1] * 10,
                flags=0,
                sequence=i + 1,
                ts_event=ts,
                ts_init=ts,
            ),
        )
    return depths


def _book_snapshot_deltas(instrument: object, count: int) -> list[OrderBookDeltas]:
    book = OrderBook(instrument.id, BookType.L2_MBP)
    batches = []

    for depth in _book_depths(instrument, count):
        book.apply_depth(depth)
        batches.append(book.to_deltas(depth.ts_event, depth.ts_init))
    return batches
