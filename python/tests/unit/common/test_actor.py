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
Test actor behavior.
"""

import datetime as dt
import inspect
import subprocess
import sys
from decimal import Decimal
from typing import ClassVar

import pytest

import nautilus_trader.model
from nautilus_trader.backtest import BacktestEngine
from nautilus_trader.backtest import BacktestEngineConfig
from nautilus_trader.common import ComponentState
from nautilus_trader.common import ComponentStateChanged
from nautilus_trader.common import CustomData
from nautilus_trader.common import DataActor
from nautilus_trader.common import ImportableActorConfig
from nautilus_trader.common import QueueCondition
from nautilus_trader.common import QueueState
from nautilus_trader.common import QueueStateChanged
from nautilus_trader.common import Signal
from nautilus_trader.common import SocketState
from nautilus_trader.common import SocketStateChanged
from nautilus_trader.common import SystemChannel
from nautilus_trader.common import TimeEvent
from nautilus_trader.core import UUID4
from nautilus_trader.model import ActorId
from nautilus_trader.model import AggressorSide
from nautilus_trader.model import Bar
from nautilus_trader.model import BarType
from nautilus_trader.model import Block
from nautilus_trader.model import Blockchain
from nautilus_trader.model import BookAction
from nautilus_trader.model import BookOrder
from nautilus_trader.model import BookType
from nautilus_trader.model import Chain
from nautilus_trader.model import ClientId
from nautilus_trader.model import ComponentId
from nautilus_trader.model import DataType
from nautilus_trader.model import Dex
from nautilus_trader.model import FundingRateUpdate
from nautilus_trader.model import IndexPriceUpdate
from nautilus_trader.model import InstrumentClose
from nautilus_trader.model import InstrumentCloseType
from nautilus_trader.model import InstrumentId
from nautilus_trader.model import InstrumentStatus
from nautilus_trader.model import MarketStatusAction
from nautilus_trader.model import MarkPriceUpdate
from nautilus_trader.model import OptionChainLegSource
from nautilus_trader.model import OptionChainReference
from nautilus_trader.model import OptionChainSlice
from nautilus_trader.model import OptionGreeks
from nautilus_trader.model import OptionSeriesId
from nautilus_trader.model import OrderBook
from nautilus_trader.model import OrderBookDelta
from nautilus_trader.model import OrderBookDeltas
from nautilus_trader.model import OrderSide
from nautilus_trader.model import Pool
from nautilus_trader.model import PoolFeeCollect
from nautilus_trader.model import PoolFlash
from nautilus_trader.model import PoolLiquidityUpdate
from nautilus_trader.model import PoolLiquidityUpdateType
from nautilus_trader.model import PoolSwap
from nautilus_trader.model import Price
from nautilus_trader.model import PriceType
from nautilus_trader.model import Quantity
from nautilus_trader.model import QuoteTick
from nautilus_trader.model import StrikeRange
from nautilus_trader.model import Symbol
from nautilus_trader.model import SyntheticInstrument
from nautilus_trader.model import Token
from nautilus_trader.model import TradeId
from nautilus_trader.model import TraderId
from nautilus_trader.model import TradeTick
from nautilus_trader.model import Venue
from nautilus_trader.trading import ExecutionAlgorithm
from nautilus_trader.trading import Strategy
from tests.providers import TestInstrumentProvider
from tests.unit.common.actor import TestActor
from tests.unit.common.actor import TestActorConfig


LIFECYCLE_METHODS = [
    "start",
    "stop",
    "resume",
    "reset",
    "dispose",
    "degrade",
    "fault",
]

HOOK_METHODS = [
    "on_start",
    "on_stop",
    "on_resume",
    "on_reset",
    "on_dispose",
    "on_degrade",
    "on_fault",
]

TYPED_CALLBACKS = [
    ("on_time_event", "time_event"),
    ("on_data", "custom_data"),
    ("on_signal", "signal"),
    ("on_component_state", "component_state_changed"),
    ("on_queue_state", "queue_state_changed"),
    ("on_socket_state", "socket_state_changed"),
    ("on_instrument", "instrument"),
    ("on_quote", "quote"),
    ("on_trade", "trade"),
    ("on_bar", "bar"),
    ("on_book_deltas", "book_deltas"),
    ("on_book", "book"),
    ("on_mark_price", "mark_price"),
    ("on_index_price", "index_price"),
    ("on_funding_rate", "funding_rate"),
    ("on_instrument_status", "instrument_status"),
    ("on_instrument_close", "instrument_close"),
    ("on_option_greeks", "option_greeks"),
    ("on_option_chain", "option_chain"),
    ("on_block", "block"),
    ("on_pool", "pool"),
    ("on_pool_swap", "pool_swap"),
    ("on_pool_liquidity_update", "pool_liquidity_update"),
    ("on_pool_fee_collect", "pool_fee_collect"),
    ("on_pool_flash", "pool_flash"),
]

HISTORICAL_CALLBACKS = [
    ("on_historical_data", "historical_data"),
    ("on_historical_quotes", "historical_quotes"),
    ("on_historical_trades", "historical_trades"),
    ("on_historical_funding_rates", "historical_funding_rates"),
    ("on_historical_bars", "historical_bars"),
    ("on_historical_mark_prices", "historical_mark_prices"),
    ("on_historical_index_prices", "historical_index_prices"),
]

NO_PARAMETERS = ()
STATE_PARAMETERS = ("state",)
COMPONENT_STATE_SUBSCRIPTION_PARAMETERS = ("component_id", "priority")
QUEUE_STATE_SUBSCRIPTION_PARAMETERS = ("channel", "priority")
SOCKET_STATE_SUBSCRIPTION_PARAMETERS = ("client_id", "endpoint", "priority")
COMPONENT_STATE_UNSUBSCRIBE_PARAMETERS = ("component_id",)
QUEUE_STATE_UNSUBSCRIBE_PARAMETERS = ("channel",)
SOCKET_STATE_UNSUBSCRIBE_PARAMETERS = ("client_id", "endpoint")

LIFECYCLE_HOOK_SIGNATURES = [
    ("on_start", NO_PARAMETERS),
    ("on_stop", NO_PARAMETERS),
    ("on_resume", NO_PARAMETERS),
    ("on_reset", NO_PARAMETERS),
    ("on_dispose", NO_PARAMETERS),
    ("on_degrade", NO_PARAMETERS),
    ("on_fault", NO_PARAMETERS),
]

SAVE_LOAD_HOOK_SIGNATURES = [
    ("on_save", NO_PARAMETERS),
    ("on_load", STATE_PARAMETERS),
]

DATA_CALLBACK_SIGNATURES = [
    ("on_time_event", ("event",)),
    ("on_data", ("data",)),
    ("on_signal", ("signal",)),
    ("on_component_state", ("event",)),
    ("on_queue_state", ("event",)),
    ("on_socket_state", ("event",)),
    ("on_instrument", ("instrument",)),
    ("on_quote", ("quote",)),
    ("on_trade", ("trade",)),
    ("on_bar", ("bar",)),
    ("on_book_deltas", ("deltas",)),
    ("on_book", ("book",)),
    ("on_mark_price", ("mark_price",)),
    ("on_index_price", ("index_price",)),
    ("on_funding_rate", ("funding_rate",)),
    ("on_instrument_status", ("status",)),
    ("on_instrument_close", ("close",)),
    ("on_option_greeks", ("greeks",)),
    ("on_option_chain", ("slice",)),
]

HISTORICAL_CALLBACK_SIGNATURES = [
    ("on_historical_data", ("data",)),
    ("on_historical_quotes", ("quotes",)),
    ("on_historical_trades", ("trades",)),
    ("on_historical_funding_rates", ("funding_rates",)),
    ("on_historical_bars", ("bars",)),
    ("on_historical_mark_prices", ("mark_prices",)),
    ("on_historical_index_prices", ("index_prices",)),
]

DEFI_CALLBACK_SIGNATURES = [
    ("on_block", ("block",)),
    ("on_pool", ("pool",)),
    ("on_pool_swap", ("swap",)),
    ("on_pool_liquidity_update", ("update",)),
    ("on_pool_fee_collect", ("update",)),
    ("on_pool_flash", ("flash",)),
]

CALLBACK_SIGNATURES = (
    LIFECYCLE_HOOK_SIGNATURES
    + SAVE_LOAD_HOOK_SIGNATURES
    + DATA_CALLBACK_SIGNATURES
    + HISTORICAL_CALLBACK_SIGNATURES
    + DEFI_CALLBACK_SIGNATURES
)

DATA_SUBSCRIPTION_PARAMETERS = ("data_type", "client_id", "params")
DATA_REQUEST_PARAMETERS = ("data_type", "client_id", "start", "end", "limit", "params")
SIGNAL_SUBSCRIPTION_PARAMETERS = ("name", "priority")
SIGNAL_UNSUBSCRIBE_PARAMETERS = ("name",)
VENUE_SUBSCRIPTION_PARAMETERS = ("venue", "client_id", "params")
VENUE_REQUEST_PARAMETERS = ("venue", "start", "end", "client_id", "params")
INSTRUMENT_SUBSCRIPTION_PARAMETERS = ("instrument_id", "client_id", "params")

BOOK_DELTAS_SUBSCRIPTION_PARAMETERS = (
    "instrument_id",
    "book_type",
    "depth",
    "client_id",
    "managed",
    "params",
)

BOOK_DEPTH_SUBSCRIPTION_PARAMETERS = (
    "instrument_id",
    "book_type",
    "depth",
    "client_id",
    "managed",
    "params",
)

BOOK_INTERVAL_SUBSCRIPTION_PARAMETERS = (
    "instrument_id",
    "book_type",
    "interval_ms",
    "depth",
    "client_id",
    "params",
)

BOOK_INTERVAL_UNSUBSCRIBE_PARAMETERS = ("instrument_id", "interval_ms", "client_id", "params")
BAR_SUBSCRIPTION_PARAMETERS = ("bar_type", "client_id", "params")
BLOCK_SUBSCRIPTION_PARAMETERS = ("chain", "client_id", "params")

OPTION_CHAIN_SUBSCRIPTION_PARAMETERS = (
    "series_id",
    "strike_range",
    "snapshot_interval_ms",
    "client_id",
    "leg_source",
    "atm_reference",
    "params",
)

INSTRUMENT_REQUEST_PARAMETERS = ("instrument_id", "start", "end", "client_id", "params")
BOOK_SNAPSHOT_REQUEST_PARAMETERS = ("instrument_id", "depth", "client_id", "params")
BOOK_DELTAS_REQUEST_PARAMETERS = ("instrument_id", "start", "end", "limit", "client_id", "params")

BOOK_DEPTH_REQUEST_PARAMETERS = (
    "instrument_id",
    "start",
    "end",
    "limit",
    "depth",
    "client_id",
    "params",
)

INSTRUMENT_HISTORY_REQUEST_PARAMETERS = (
    "instrument_id",
    "start",
    "end",
    "limit",
    "client_id",
    "params",
)

BAR_REQUEST_PARAMETERS = ("bar_type", "start", "end", "limit", "client_id", "params")
OPTION_CHAIN_UNSUBSCRIBE_PARAMETERS = ("series_id", "client_id")
PUBLISH_DATA_PARAMETERS = ("data_type", "data")
PUBLISH_SIGNAL_PARAMETERS = ("name", "value", "ts_event")
SYNTHETIC_PARAMETERS = ("synthetic",)
DATA_OPERATION_REGISTRATION_ERROR = (
    "DataActor must be registered before publishing, managing synthetics, or requesting data"
)

REGISTRATION_REQUIRED_SIGNATURES = [
    ("publish_data", PUBLISH_DATA_PARAMETERS),
    ("publish_signal", PUBLISH_SIGNAL_PARAMETERS),
    ("add_synthetic", SYNTHETIC_PARAMETERS),
    ("update_synthetic", SYNTHETIC_PARAMETERS),
    ("subscribe_data", DATA_SUBSCRIPTION_PARAMETERS),
    ("subscribe_signal", SIGNAL_SUBSCRIPTION_PARAMETERS),
    ("subscribe_component_state", COMPONENT_STATE_SUBSCRIPTION_PARAMETERS),
    ("subscribe_queue_state", QUEUE_STATE_SUBSCRIPTION_PARAMETERS),
    ("subscribe_socket_state", SOCKET_STATE_SUBSCRIPTION_PARAMETERS),
    ("subscribe_instruments", VENUE_SUBSCRIPTION_PARAMETERS),
    ("subscribe_instrument", INSTRUMENT_SUBSCRIPTION_PARAMETERS),
    ("subscribe_book_deltas", BOOK_DELTAS_SUBSCRIPTION_PARAMETERS),
    ("subscribe_book_depth", BOOK_DEPTH_SUBSCRIPTION_PARAMETERS),
    ("subscribe_book_at_interval", BOOK_INTERVAL_SUBSCRIPTION_PARAMETERS),
    ("subscribe_quotes", INSTRUMENT_SUBSCRIPTION_PARAMETERS),
    ("subscribe_trades", INSTRUMENT_SUBSCRIPTION_PARAMETERS),
    ("subscribe_bars", BAR_SUBSCRIPTION_PARAMETERS),
    ("subscribe_mark_prices", INSTRUMENT_SUBSCRIPTION_PARAMETERS),
    ("subscribe_index_prices", INSTRUMENT_SUBSCRIPTION_PARAMETERS),
    ("subscribe_funding_rates", INSTRUMENT_SUBSCRIPTION_PARAMETERS),
    ("subscribe_option_greeks", INSTRUMENT_SUBSCRIPTION_PARAMETERS),
    ("subscribe_instrument_status", INSTRUMENT_SUBSCRIPTION_PARAMETERS),
    ("subscribe_instrument_close", INSTRUMENT_SUBSCRIPTION_PARAMETERS),
    ("subscribe_option_chain", OPTION_CHAIN_SUBSCRIPTION_PARAMETERS),
    ("subscribe_blocks", BLOCK_SUBSCRIPTION_PARAMETERS),
    ("subscribe_pool", INSTRUMENT_SUBSCRIPTION_PARAMETERS),
    ("subscribe_pool_swaps", INSTRUMENT_SUBSCRIPTION_PARAMETERS),
    ("subscribe_pool_liquidity_updates", INSTRUMENT_SUBSCRIPTION_PARAMETERS),
    ("subscribe_pool_fee_collects", INSTRUMENT_SUBSCRIPTION_PARAMETERS),
    ("subscribe_pool_flash_events", INSTRUMENT_SUBSCRIPTION_PARAMETERS),
    ("unsubscribe_data", DATA_SUBSCRIPTION_PARAMETERS),
    ("unsubscribe_signal", SIGNAL_UNSUBSCRIBE_PARAMETERS),
    ("unsubscribe_component_state", COMPONENT_STATE_UNSUBSCRIBE_PARAMETERS),
    ("unsubscribe_queue_state", QUEUE_STATE_UNSUBSCRIBE_PARAMETERS),
    ("unsubscribe_socket_state", SOCKET_STATE_UNSUBSCRIBE_PARAMETERS),
    ("unsubscribe_instruments", VENUE_SUBSCRIPTION_PARAMETERS),
    ("unsubscribe_instrument", INSTRUMENT_SUBSCRIPTION_PARAMETERS),
    ("unsubscribe_book_deltas", INSTRUMENT_SUBSCRIPTION_PARAMETERS),
    ("unsubscribe_book_depth", INSTRUMENT_SUBSCRIPTION_PARAMETERS),
    ("unsubscribe_book_at_interval", BOOK_INTERVAL_UNSUBSCRIBE_PARAMETERS),
    ("unsubscribe_quotes", INSTRUMENT_SUBSCRIPTION_PARAMETERS),
    ("unsubscribe_trades", INSTRUMENT_SUBSCRIPTION_PARAMETERS),
    ("unsubscribe_bars", BAR_SUBSCRIPTION_PARAMETERS),
    ("unsubscribe_mark_prices", INSTRUMENT_SUBSCRIPTION_PARAMETERS),
    ("unsubscribe_index_prices", INSTRUMENT_SUBSCRIPTION_PARAMETERS),
    ("unsubscribe_funding_rates", INSTRUMENT_SUBSCRIPTION_PARAMETERS),
    ("unsubscribe_option_greeks", INSTRUMENT_SUBSCRIPTION_PARAMETERS),
    ("unsubscribe_instrument_status", INSTRUMENT_SUBSCRIPTION_PARAMETERS),
    ("unsubscribe_instrument_close", INSTRUMENT_SUBSCRIPTION_PARAMETERS),
    ("unsubscribe_option_chain", OPTION_CHAIN_UNSUBSCRIBE_PARAMETERS),
    ("unsubscribe_blocks", BLOCK_SUBSCRIPTION_PARAMETERS),
    ("unsubscribe_pool", INSTRUMENT_SUBSCRIPTION_PARAMETERS),
    ("unsubscribe_pool_swaps", INSTRUMENT_SUBSCRIPTION_PARAMETERS),
    ("unsubscribe_pool_liquidity_updates", INSTRUMENT_SUBSCRIPTION_PARAMETERS),
    ("unsubscribe_pool_fee_collects", INSTRUMENT_SUBSCRIPTION_PARAMETERS),
    ("unsubscribe_pool_flash_events", INSTRUMENT_SUBSCRIPTION_PARAMETERS),
    ("request_data", (*DATA_REQUEST_PARAMETERS, "callback")),
    ("request_instrument", (*INSTRUMENT_REQUEST_PARAMETERS, "callback")),
    ("request_instruments", (*VENUE_REQUEST_PARAMETERS, "callback")),
    ("request_book_snapshot", (*BOOK_SNAPSHOT_REQUEST_PARAMETERS, "callback")),
    ("request_book_deltas", (*BOOK_DELTAS_REQUEST_PARAMETERS, "callback")),
    ("request_book_depth", (*BOOK_DEPTH_REQUEST_PARAMETERS, "callback")),
    ("request_quotes", (*INSTRUMENT_HISTORY_REQUEST_PARAMETERS, "callback")),
    ("request_trades", (*INSTRUMENT_HISTORY_REQUEST_PARAMETERS, "callback")),
    ("request_funding_rates", (*INSTRUMENT_HISTORY_REQUEST_PARAMETERS, "callback")),
    ("request_bars", (*BAR_REQUEST_PARAMETERS, "callback")),
]

REMOVED_ORDER_EVENT_METHODS = [
    "on_order_filled",
    "on_order_canceled",
    "subscribe_order_fills",
    "subscribe_order_cancels",
    "unsubscribe_order_fills",
    "unsubscribe_order_cancels",
]

HISTORICAL_REQUEST_DATETIME_CASES = [
    pytest.param("datetime-utc", id="datetime-utc"),
    pytest.param("pandas-timestamp-utc", id="pandas-timestamp-utc"),
    pytest.param("pandas-timestamp-utc-nanos", id="pandas-timestamp-utc-nanos"),
]


def _make_recording_method(method_name: str) -> object:
    def method(self: object, *args: object) -> None:
        """
        Run the method.
        """
        self.calls.append((method_name, args))

    return method


def _create_recording_actor_type() -> object:
    attrs = {}
    for method_name in HOOK_METHODS:
        attrs[method_name] = _make_recording_method(method_name)

    for method_name, _sample_name in TYPED_CALLBACKS + HISTORICAL_CALLBACKS:
        attrs[method_name] = _make_recording_method(method_name)

    return type("RecordingActor", (TestActor,), attrs)


RecordingActor = _create_recording_actor_type()


class FirstDefaultActor(DataActor):
    """
    Collect first default actor tests.
    """


class SecondDefaultActor(DataActor):
    """
    Collect second default actor tests.
    """


def test_data_actor_derives_default_id_from_runtime_class() -> None:
    """
    Test data actor derives default id from runtime class.
    """
    base = DataActor()
    first = FirstDefaultActor()
    second = SecondDefaultActor(TestActorConfig(actor_id=None))

    assert base.actor_id == ActorId("DataActor")
    assert first.actor_id == ActorId("FirstDefaultActor")
    assert first.log.name == "FirstDefaultActor"
    assert second.actor_id == ActorId("SecondDefaultActor")
    assert second.log.name == "SecondDefaultActor"


def test_data_actor_retains_configured_id_over_runtime_class() -> None:
    """
    Test data actor retains configured id over runtime class.
    """
    actor = FirstDefaultActor(TestActorConfig(actor_id=ActorId("CONFIGURED-001")))

    assert actor.actor_id == ActorId("CONFIGURED-001")
    assert actor.log.name == "CONFIGURED-001"


def test_backtest_engine_registers_distinct_default_actor_ids() -> None:
    """
    Test backtest engine registers distinct default actor ids.
    """
    engine = BacktestEngine(BacktestEngineConfig(bypass_logging=True, run_analysis=False))
    first = FirstDefaultActor()
    second = SecondDefaultActor()

    try:
        engine.add_actor(first)
        engine.add_actor(second)

        assert first.actor_id == ActorId("FirstDefaultActor")
        assert first.state() == ComponentState.READY
        assert second.actor_id == ActorId("SecondDefaultActor")
        assert second.state() == ComponentState.READY
    finally:
        engine.dispose()


def test_component_state_changed_exposes_all_fields() -> None:
    """
    Test component state changed exposes all fields.
    """
    trader_id = TraderId("TRADER-001")
    component_id = ComponentId("MyStrategy-001")
    event_id = UUID4()
    config = {"mode": "live"}

    event = ComponentStateChanged(
        trader_id,
        component_id,
        "MyStrategy",
        ComponentState.RUNNING,
        config,
        event_id,
        29,
        31,
    )

    assert type(event) is ComponentStateChanged
    assert event.trader_id == trader_id
    assert type(event.component_id) is ComponentId
    assert event.component_id == component_id
    assert event.component_type == "MyStrategy"
    assert type(event.state) is ComponentState
    assert event.state == ComponentState.RUNNING
    assert event.config == config
    assert event.event_id == event_id
    assert event.ts_event == 29
    assert event.ts_init == 31
    assert event == ComponentStateChanged(
        trader_id,
        component_id,
        "MyStrategy",
        ComponentState.RUNNING,
        config,
        event_id,
        29,
        31,
    )
    assert repr(event) == (
        f"ComponentStateChanged(trader_id={trader_id}, component_id={component_id}, "
        f"component_type=MyStrategy, state=RUNNING, event_id={event_id})"
    )


def test_queue_state_changed_exposes_all_fields() -> None:
    """
    Test queue state changed exposes all fields.
    """
    trader_id = TraderId("TRADER-001")
    event_id = UUID4()

    event = QueueStateChanged(
        trader_id,
        SystemChannel.EXEC_COMMANDS,
        QueueCondition.BACKLOGGED,
        QueueState.TRIGGERED,
        17,
        23,
        event_id,
        29,
        31,
    )

    assert type(event) is QueueStateChanged
    assert event.trader_id == trader_id
    assert type(event.channel) is SystemChannel
    assert event.channel == SystemChannel.EXEC_COMMANDS
    assert type(event.condition) is QueueCondition
    assert event.condition == QueueCondition.BACKLOGGED
    assert type(event.state) is QueueState
    assert event.state == QueueState.TRIGGERED
    assert event.queue_depth == 17
    assert event.mean_dispatch_ns == 23
    assert event.event_id == event_id
    assert event.ts_event == 29
    assert event.ts_init == 31
    assert event == QueueStateChanged(
        trader_id,
        SystemChannel.EXEC_COMMANDS,
        QueueCondition.BACKLOGGED,
        QueueState.TRIGGERED,
        17,
        23,
        event_id,
        29,
        31,
    )
    assert repr(event) == (
        f"QueueStateChanged(trader_id={trader_id}, channel=ExecCommands, "
        "condition=Backlogged, state=Triggered, queue_depth=17, mean_dispatch_ns=23, "
        f"event_id={event_id})"
    )


@pytest.mark.parametrize(
    ("venue", "state"),
    [
        pytest.param(Venue("BINANCE"), SocketState.CONNECTED, id="connected-with-venue"),
        pytest.param(None, SocketState.DISCONNECTED, id="disconnected-without-venue"),
    ],
)
def test_socket_state_changed_exposes_all_fields(venue: Venue, state: object) -> None:
    """
    Test socket state changed exposes all fields.
    """
    trader_id = TraderId("TRADER-001")
    client_id = ClientId("BINANCE")
    endpoint = "binance-futures-market-streams"
    event_id = UUID4()

    event = SocketStateChanged(
        trader_id,
        client_id,
        venue,
        endpoint,
        state,
        event_id,
        11,
        13,
    )

    assert type(event) is SocketStateChanged
    assert event.trader_id == trader_id
    assert event.client_id == client_id
    assert event.venue == venue
    assert event.endpoint == endpoint
    assert type(event.state) is SocketState
    assert event.state == state
    assert event.event_id == event_id
    assert event.ts_event == 11
    assert event.ts_init == 13
    assert event == SocketStateChanged(
        trader_id,
        client_id,
        venue,
        endpoint,
        state,
        event_id,
        11,
        13,
    )
    venue_repr = f'Some("{venue}")' if venue is not None else "None"
    state_repr = "Connected" if state == SocketState.CONNECTED else "Disconnected"
    assert repr(event) == (
        f"SocketStateChanged(trader_id={trader_id}, client_id={client_id}, "
        f"venue={venue_repr}, endpoint={endpoint}, state={state_repr}, event_id={event_id})"
    )


class HistoricalRequestProbeActor(TestActor):
    """
    Collect historical request probe actor tests.
    """

    observed_request_ids: ClassVar[dict[str, object]] = {}
    request_time = dt.datetime(1970, 1, 1, tzinfo=dt.UTC)

    def on_start(self) -> None:
        """
        On start.
        """
        instrument_id = InstrumentId.from_str("AUD/USD.SIM")
        client_id = ClientId("SIM")
        venue = Venue("SIM")
        bar_type = BarType.from_str("AUD/USD.SIM-1-MINUTE-LAST-EXTERNAL")
        request_time = type(self).request_time

        type(self).observed_request_ids = {
            "data": self.request_data(
                DataType("TestData"),
                client_id,
                start=request_time,
                limit=1,
                params={"kind": "data"},
            ),
            "instrument": self.request_instrument(
                instrument_id,
                start=request_time,
                params={"kind": "instrument"},
            ),
            "instruments": self.request_instruments(
                venue,
                end=request_time,
                params={"kind": "instruments"},
            ),
            "book_snapshot": self.request_book_snapshot(
                instrument_id,
                depth=5,
                params={"kind": "snapshot"},
            ),
            "book_deltas": self.request_book_deltas(
                instrument_id,
                start=request_time,
                limit=1,
                params={"kind": "deltas"},
            ),
            "book_depth": self.request_book_depth(
                instrument_id,
                end=request_time,
                limit=2,
                depth=5,
                params={"kind": "depth"},
            ),
            "quotes": self.request_quotes(
                instrument_id,
                start=request_time,
                limit=1,
                params={"kind": "quotes"},
            ),
            "trades": self.request_trades(
                instrument_id,
                end=request_time,
                limit=1,
                params={"kind": "trades"},
            ),
            "funding_rates": self.request_funding_rates(
                instrument_id,
                start=request_time,
                limit=1,
                params={"kind": "funding-rates"},
            ),
            "bars": self.request_bars(
                bar_type,
                end=request_time,
                limit=1,
                params={"kind": "bars"},
            ),
        }


def test_data_actor_pre_registration_surface(actor: DataActor) -> None:
    """
    Test data actor pre registration surface.
    """
    assert isinstance(actor, DataActor)
    assert actor.log.name == "ACTOR-001"
    assert actor.actor_id == ActorId("ACTOR-001")
    assert actor.trader_id is None
    assert actor.state() == ComponentState.PRE_INITIALIZED
    assert actor.is_ready() is False
    assert actor.is_running() is False
    assert actor.is_stopped() is False
    assert actor.is_degraded() is False
    assert actor.is_faulted() is False
    assert actor.is_disposed() is False

    with pytest.raises(RuntimeError, match="registered with a trader"):
        _ = actor.clock

    with pytest.raises(RuntimeError, match="registered with a trader"):
        _ = actor.cache


@pytest.mark.parametrize("method_name", LIFECYCLE_METHODS)
def test_data_actor_lifecycle_methods_reject_pre_initialized_state(
    actor: DataActor,
    method_name: str,
) -> None:
    """
    Test data actor lifecycle methods reject pre initialized state.
    """
    with pytest.raises(RuntimeError, match="Invalid state trigger PRE_INITIALIZED"):
        getattr(actor, method_name)()


@pytest.mark.parametrize("method_name", HOOK_METHODS)
def test_data_actor_lifecycle_hooks_are_callable(actor: DataActor, method_name: str) -> None:
    """
    Test data actor lifecycle hooks are callable.
    """
    assert getattr(actor, method_name)() is None


@pytest.mark.parametrize("method_name", HOOK_METHODS)
def test_data_actor_overridden_lifecycle_hooks_are_called(
    recording_actor: object,
    method_name: str,
) -> None:
    """
    Test data actor overridden lifecycle hooks are called.
    """
    assert getattr(recording_actor, method_name)() is None

    assert recording_actor.calls[-1] == (method_name, ())


@pytest.mark.parametrize(("method_name", "sample_name"), TYPED_CALLBACKS)
def test_data_actor_typed_callbacks_accept_runtime_objects(
    actor: DataActor,
    sample_objects: object,
    method_name: str,
    sample_name: object,
) -> None:
    """
    Test data actor typed callbacks accept runtime objects.
    """
    assert getattr(actor, method_name)(sample_objects[sample_name]) is None


@pytest.mark.parametrize(("method_name", "sample_name"), TYPED_CALLBACKS)
def test_data_actor_overridden_typed_callbacks_receive_runtime_objects(
    recording_actor: object,
    sample_objects: object,
    method_name: str,
    sample_name: object,
) -> None:
    """
    Test data actor overridden typed callbacks receive runtime objects.
    """
    payload = sample_objects[sample_name]

    assert getattr(recording_actor, method_name)(payload) is None

    call_name, call_args = recording_actor.calls[-1]
    assert call_name == method_name
    assert call_args == (payload,)
    assert call_args[0] is payload


def test_data_actor_overridden_pool_swap_callback_exposes_raw_payload(
    recording_actor: object,
    sample_objects: object,
) -> None:
    """
    Test data actor overridden pool swap callback exposes raw payload.
    """
    payload = sample_objects["pool_swap"]

    assert recording_actor.on_pool_swap(payload) is None

    call_name, call_args = recording_actor.calls[-1]
    assert call_name == "on_pool_swap"
    assert call_args == (payload,)

    swap = call_args[0]
    assert swap is payload
    assert swap.recipient == "0x0000000000000000000000000000000000000005"
    assert swap.amount0 == "1"
    assert swap.amount1 == "-2"
    assert swap.sqrt_price_x96 == "79228162514264337593543950336"
    assert swap.liquidity == "100"
    assert swap.tick == 1


@pytest.mark.parametrize(("method_name", "sample_name"), HISTORICAL_CALLBACKS)
def test_data_actor_historical_callbacks_accept_runtime_objects(
    actor: DataActor,
    sample_objects: object,
    method_name: str,
    sample_name: object,
) -> None:
    """
    Test data actor historical callbacks accept runtime objects.
    """
    assert getattr(actor, method_name)(sample_objects[sample_name]) is None


@pytest.mark.parametrize(("method_name", "sample_name"), HISTORICAL_CALLBACKS)
def test_data_actor_overridden_historical_callbacks_receive_runtime_objects(
    recording_actor: object,
    sample_objects: object,
    method_name: str,
    sample_name: object,
) -> None:
    """
    Test data actor overridden historical callbacks receive runtime objects.
    """
    payload = sample_objects[sample_name]

    assert getattr(recording_actor, method_name)(payload) is None

    call_name, call_args = recording_actor.calls[-1]
    assert call_name == method_name
    assert call_args == (payload,)
    assert call_args[0] is payload


def test_data_actor_shutdown_system_signature_exposes_optional_reason(actor: DataActor) -> None:
    """
    Test data actor shutdown system signature exposes optional reason.
    """
    signature = inspect.signature(actor.shutdown_system)
    parameter = signature.parameters["reason"]

    assert list(signature.parameters) == ["reason"]
    assert parameter.default is None


def test_data_actor_shutdown_system_requires_registration(actor: DataActor) -> None:
    """
    Test data actor shutdown system requires registration.
    """
    with pytest.raises(RuntimeError, match="registered"):
        actor.shutdown_system("unit test shutdown")


def _subscription_registration_cases() -> object:
    instrument_id = InstrumentId.from_str("AUD/USD.SIM")
    bar_type = BarType.from_str("AUD/USD.SIM-1-MINUTE-LAST-EXTERNAL")
    series_id = OptionSeriesId.from_expiry("DERIBIT", "BTC", "USD", "2024-03-29")
    strike_range = StrikeRange.atm_relative(1, 1)

    return [
        ("subscribe_data", (DataType("TestData"),)),
        ("subscribe_signal", ("risk",)),
        ("subscribe_component_state", ()),
        ("subscribe_queue_state", ()),
        ("subscribe_socket_state", ()),
        ("subscribe_instruments", (Venue("SIM"),)),
        ("subscribe_instrument", (instrument_id,)),
        ("subscribe_book_deltas", (instrument_id, BookType.L2_MBP)),
        ("subscribe_book_depth", (instrument_id, BookType.L2_MBP)),
        ("subscribe_book_at_interval", (instrument_id, BookType.L2_MBP, 100)),
        ("subscribe_quotes", (instrument_id,)),
        ("subscribe_trades", (instrument_id,)),
        ("subscribe_bars", (bar_type,)),
        ("subscribe_mark_prices", (instrument_id,)),
        ("subscribe_index_prices", (instrument_id,)),
        ("subscribe_funding_rates", (instrument_id,)),
        ("subscribe_option_greeks", (instrument_id,)),
        ("subscribe_instrument_status", (instrument_id,)),
        ("subscribe_instrument_close", (instrument_id,)),
        ("subscribe_option_chain", (series_id, strike_range)),
        ("subscribe_blocks", (Blockchain.BASE,)),
        ("subscribe_pool", (instrument_id,)),
        ("subscribe_pool_swaps", (instrument_id,)),
        ("subscribe_pool_liquidity_updates", (instrument_id,)),
        ("subscribe_pool_fee_collects", (instrument_id,)),
        ("subscribe_pool_flash_events", (instrument_id,)),
        ("unsubscribe_data", (DataType("TestData"),)),
        ("unsubscribe_signal", ("risk",)),
        ("unsubscribe_component_state", ()),
        ("unsubscribe_queue_state", ()),
        ("unsubscribe_socket_state", ()),
        ("unsubscribe_instruments", (Venue("SIM"),)),
        ("unsubscribe_instrument", (instrument_id,)),
        ("unsubscribe_book_deltas", (instrument_id,)),
        ("unsubscribe_book_depth", (instrument_id,)),
        ("unsubscribe_book_at_interval", (instrument_id, 100)),
        ("unsubscribe_quotes", (instrument_id,)),
        ("unsubscribe_trades", (instrument_id,)),
        ("unsubscribe_bars", (bar_type,)),
        ("unsubscribe_mark_prices", (instrument_id,)),
        ("unsubscribe_index_prices", (instrument_id,)),
        ("unsubscribe_funding_rates", (instrument_id,)),
        ("unsubscribe_option_greeks", (instrument_id,)),
        ("unsubscribe_instrument_status", (instrument_id,)),
        ("unsubscribe_instrument_close", (instrument_id,)),
        ("unsubscribe_option_chain", (series_id,)),
        ("unsubscribe_blocks", (Blockchain.BASE,)),
        ("unsubscribe_pool", (instrument_id,)),
        ("unsubscribe_pool_swaps", (instrument_id,)),
        ("unsubscribe_pool_liquidity_updates", (instrument_id,)),
        ("unsubscribe_pool_fee_collects", (instrument_id,)),
        ("unsubscribe_pool_flash_events", (instrument_id,)),
    ]


def _data_operation_registration_cases() -> object:
    instrument_id = InstrumentId.from_str("AUD/USD.SIM")
    bar_type = BarType.from_str("AUD/USD.SIM-1-MINUTE-LAST-EXTERNAL")
    custom_data = _model_custom_data()
    synthetic = _synthetic("(BTCUSDT.BINANCE + ETHUSDT.BINANCE) / 2")

    return [
        ("publish_data", (custom_data.data_type, custom_data)),
        ("publish_signal", ("risk", "value")),
        ("add_synthetic", (synthetic,)),
        ("update_synthetic", (synthetic,)),
        ("request_data", (DataType("TestData"), ClientId("SIM"))),
        ("request_instrument", (instrument_id,)),
        ("request_instruments", (Venue("SIM"),)),
        ("request_book_snapshot", (instrument_id,)),
        ("request_book_deltas", (instrument_id,)),
        ("request_book_depth", (instrument_id,)),
        ("request_quotes", (instrument_id,)),
        ("request_trades", (instrument_id,)),
        ("request_funding_rates", (instrument_id,)),
        ("request_bars", (bar_type,)),
    ]


def _model_custom_data() -> object:
    class Payload:
        """
        Collect payload tests.
        """

        ts_event = 3
        ts_init = 4

    return nautilus_trader.model.CustomData(DataType("Payload"), Payload())


def _synthetic(formula: object) -> object:
    return SyntheticInstrument(
        symbol=Symbol("BTC-ETH"),
        price_precision=8,
        components=[
            TestInstrumentProvider.btcusdt_binance().id,
            TestInstrumentProvider.ethusdt_binance().id,
        ],
        formula=formula,
        ts_event=0,
        ts_init=1,
    )


@pytest.mark.parametrize(("method_name", "args"), _subscription_registration_cases())
def test_data_actor_subscriptions_require_registration(
    actor: DataActor,
    method_name: str,
    args: tuple[object, ...],
) -> None:
    """
    Test data actor subscriptions require registration.
    """
    with pytest.raises(RuntimeError) as exc_info:
        getattr(actor, method_name)(*args)

    assert str(exc_info.value) == "DataActor must be registered before managing subscriptions"


@pytest.mark.parametrize(("method_name", "args"), _data_operation_registration_cases())
def test_data_actor_data_operations_require_registration(
    actor: DataActor,
    method_name: str,
    args: tuple[object, ...],
) -> None:
    """
    Test data actor data operations require registration.
    """
    with pytest.raises(RuntimeError) as exc_info:
        getattr(actor, method_name)(*args)

    assert str(exc_info.value) == DATA_OPERATION_REGISTRATION_ERROR


def test_data_actor_registration_precedes_publish_signal_conversion(actor: DataActor) -> None:
    """
    Test data actor registration precedes publish signal conversion.
    """

    class InvalidSignalValue:
        """
        Collect invalid signal value tests.
        """

        def __str__(self) -> str:
            """
            Str.
            """
            raise ValueError("invalid signal value")

    with pytest.raises(RuntimeError) as exc_info:
        actor.publish_signal("risk", InvalidSignalValue())

    assert str(exc_info.value) == DATA_OPERATION_REGISTRATION_ERROR


def test_data_actor_registration_precedes_request_params_conversion(actor: DataActor) -> None:
    """
    Test data actor registration precedes request params conversion.
    """
    with pytest.raises(RuntimeError) as exc_info:
        actor.request_instruments(params={"invalid": object()})

    assert str(exc_info.value) == DATA_OPERATION_REGISTRATION_ERROR


def test_data_actor_unregistered_publish_signal_does_not_abort_subprocess() -> None:
    """
    Test data actor unregistered publish signal does not abort subprocess.
    """
    code = (
        "from nautilus_trader.common import DataActor\n"
        "try:\n"
        "    DataActor().publish_signal('risk', 'value')\n"
        "except RuntimeError as e:\n"
        "    print(e)\n"
    )
    result = subprocess.run(
        [sys.executable, "-c", code],
        capture_output=True,
        text=True,
        encoding="utf-8",
        check=False,
    )

    assert result.returncode == 0, result.stderr
    assert result.stdout.strip() == DATA_OPERATION_REGISTRATION_ERROR


def test_data_actor_data_operations_succeed_when_registered(actor: DataActor) -> None:
    """
    Test data actor data operations succeed when registered.
    """
    engine = BacktestEngine(BacktestEngineConfig(bypass_logging=True, run_analysis=False))
    custom_data = _model_custom_data()
    synthetic = _synthetic("(BTCUSDT.BINANCE + ETHUSDT.BINANCE) / 2")
    updated = _synthetic("BTCUSDT.BINANCE + ETHUSDT.BINANCE")
    engine.add_actor(actor)

    try:
        assert actor.publish_data(custom_data.data_type, custom_data) is None
        assert actor.publish_signal("risk", "value") is None
        assert actor.add_synthetic(synthetic) is None
        assert actor.update_synthetic(updated) is None
        assert actor.cache.synthetic(updated.id) == updated
    finally:
        engine.dispose()


def test_data_actor_subscription_validation_precedes_registration(actor: DataActor) -> None:
    """
    Test data actor subscription validation precedes registration.
    """
    instrument_id = InstrumentId.from_str("AUD/USD.SIM")

    with pytest.raises(ValueError, match="interval_ms must be > 0"):
        actor.subscribe_book_at_interval(
            instrument_id,
            BookType.L2_MBP,
            0,
            params={"invalid": object()},
        )


def test_data_actor_registration_precedes_params_conversion(actor: DataActor) -> None:
    """
    Test data actor registration precedes params conversion.
    """
    with pytest.raises(RuntimeError) as exc_info:
        actor.subscribe_data(DataType("TestData"), params={"invalid": object()})

    assert str(exc_info.value) == "DataActor must be registered before managing subscriptions"


def test_component_state_changed_subscription_priority_defaults_to_none(actor: DataActor) -> None:
    """
    Test component state changed subscription priority defaults to none.
    """
    signature = inspect.signature(actor.subscribe_component_state)

    assert signature.parameters["component_id"].default is None
    assert signature.parameters["priority"].default is None


def test_queue_state_changed_subscription_priority_defaults_to_none(actor: DataActor) -> None:
    """
    Test queue state changed subscription priority defaults to none.
    """
    signature = inspect.signature(actor.subscribe_queue_state)

    assert signature.parameters["priority"].default is None


def test_socket_state_changed_subscription_priority_defaults_to_none(actor: DataActor) -> None:
    """
    Test socket state changed subscription priority defaults to none.
    """
    signature = inspect.signature(actor.subscribe_socket_state)

    assert signature.parameters["priority"].default is None


@pytest.mark.parametrize(("method_name", "parameter_names"), CALLBACK_SIGNATURES)
def test_data_actor_callback_methods_expose_expected_signatures(
    actor: DataActor,
    method_name: str,
    parameter_names: object,
) -> None:
    """
    Test data actor callback methods expose expected signatures.
    """
    signature = inspect.signature(getattr(actor, method_name))

    assert tuple(signature.parameters) == parameter_names


@pytest.mark.parametrize(("method_name", "parameter_names"), REGISTRATION_REQUIRED_SIGNATURES)
def test_data_actor_registration_gated_methods_expose_expected_signatures(
    actor: DataActor,
    method_name: str,
    parameter_names: object,
) -> None:
    """
    Test data actor registration gated methods expose expected signatures.
    """
    signature = inspect.signature(getattr(actor, method_name))

    assert tuple(signature.parameters) == parameter_names


@pytest.mark.parametrize("method_name", REMOVED_ORDER_EVENT_METHODS)
def test_data_actor_order_event_methods_are_not_exposed(actor: DataActor, method_name: str) -> None:
    """
    Test data actor order event methods are not exposed.
    """
    assert not hasattr(actor, method_name)


@pytest.mark.parametrize("request_time", HISTORICAL_REQUEST_DATETIME_CASES)
def test_data_actor_historical_requests_accept_datetimes_when_registered(
    request_time: object,
) -> None:
    """
    Test data actor historical requests accept datetimes when registered.
    """
    HistoricalRequestProbeActor.observed_request_ids = {}
    HistoricalRequestProbeActor.request_time = _historical_request_time(request_time)
    engine = BacktestEngine(BacktestEngineConfig(bypass_logging=True, run_analysis=False))
    engine.add_actor_from_config(
        ImportableActorConfig(
            actor_path="tests.unit.common.test_actor:HistoricalRequestProbeActor",
            config_path="tests.unit.common.actor:TestActorConfig",
            config={"actor_id": "HISTORICAL-REQUEST-ACTOR"},
        ),
    )

    try:
        engine.run()

        assert set(HistoricalRequestProbeActor.observed_request_ids) == {
            "data",
            "instrument",
            "instruments",
            "book_snapshot",
            "book_deltas",
            "book_depth",
            "quotes",
            "trades",
            "funding_rates",
            "bars",
        }

        for request_id in HistoricalRequestProbeActor.observed_request_ids.values():
            assert UUID4.from_str(request_id)
    finally:
        engine.dispose()


def _historical_request_time(request_time: object) -> object:
    if request_time == "datetime-utc":
        return dt.datetime(1970, 1, 1, tzinfo=dt.UTC)

    pd = pytest.importorskip("pandas")
    if request_time == "pandas-timestamp-utc":
        return pd.Timestamp("1970-01-01T00:00:00Z")

    if request_time == "pandas-timestamp-utc-nanos":
        return pd.Timestamp(0, unit="ns", tz="UTC")

    raise ValueError(f"Unknown historical request datetime case: {request_time}")


@pytest.fixture
def actor() -> object:
    """
    Actor.
    """
    config = TestActorConfig(
        actor_id=ActorId("ACTOR-001"),
        log_events=False,
        log_commands=False,
    )

    return TestActor(config)


@pytest.fixture
def recording_actor() -> object:
    """
    Record actor events.
    """
    config = TestActorConfig(
        actor_id=ActorId("ACTOR-001"),
        log_events=False,
        log_commands=False,
    )

    actor = RecordingActor(config)
    actor.calls = []
    return actor


@pytest.fixture
def sample_objects() -> object:
    """
    Sample objects.
    """
    instrument = TestInstrumentProvider.audusd_sim()
    quote = _make_quote(instrument.id)
    trade = _make_trade(instrument.id)
    bar = _make_bar(instrument.id)
    book_deltas = _make_book_deltas(instrument.id)
    option_greeks = _make_option_greeks()
    option_chain = _make_option_chain()
    time_event = TimeEvent("timer", UUID4(), 5, 6)
    block = _make_block()
    pool = _make_pool()
    custom_data = CustomData(DataType("X"), [1, 2], 3, 4)
    mark_price = MarkPriceUpdate(instrument.id, Price.from_str("1.00000"), 1, 2)
    index_price = IndexPriceUpdate(instrument.id, Price.from_str("1.00000"), 1, 2)
    funding_rate = FundingRateUpdate(instrument.id, Decimal("0.0001"), 1, 2, interval=480)

    component_state_changed = ComponentStateChanged(
        TraderId("TRADER-001"),
        ComponentId("MyStrategy-001"),
        "MyStrategy",
        ComponentState.RUNNING,
        {},
        UUID4(),
        7,
        8,
    )

    queue_state_changed = QueueStateChanged(
        TraderId("TRADER-001"),
        SystemChannel.EXEC_COMMANDS,
        QueueCondition.BACKLOGGED,
        QueueState.TRIGGERED,
        17,
        23,
        UUID4(),
        7,
        8,
    )

    socket_state_changed = SocketStateChanged(
        TraderId("TRADER-001"),
        ClientId("BINANCE"),
        Venue("BINANCE"),
        "binance-futures-market-streams",
        SocketState.CONNECTED,
        UUID4(),
        7,
        8,
    )

    return {
        "time_event": time_event,
        "custom_data": custom_data,
        "signal": Signal("sig", "value", 1, 2),
        "component_state_changed": component_state_changed,
        "queue_state_changed": queue_state_changed,
        "socket_state_changed": socket_state_changed,
        "instrument": instrument,
        "quote": quote,
        "trade": trade,
        "bar": bar,
        "book_deltas": book_deltas,
        "book": OrderBook(instrument.id, BookType.L2_MBP),
        "mark_price": mark_price,
        "index_price": index_price,
        "funding_rate": funding_rate,
        "instrument_status": InstrumentStatus(instrument.id, MarketStatusAction.TRADING, 1, 2),
        "instrument_close": InstrumentClose(
            instrument.id,
            Price.from_str("1.00000"),
            InstrumentCloseType.END_OF_SESSION,
            1,
            2,
        ),
        "option_greeks": option_greeks,
        "option_chain": option_chain,
        "block": block,
        "pool": pool,
        "pool_swap": _make_pool_swap(pool),
        "pool_liquidity_update": _make_pool_liquidity_update(pool),
        "pool_fee_collect": _make_pool_fee_collect(pool),
        "pool_flash": _make_pool_flash(pool),
        "historical_data": [custom_data],
        "historical_quotes": [quote],
        "historical_trades": [trade],
        "historical_funding_rates": [funding_rate],
        "historical_bars": [bar],
        "historical_mark_prices": [mark_price],
        "historical_index_prices": [index_price],
    }


def _make_quote(instrument_id: InstrumentId) -> object:
    return QuoteTick(
        instrument_id,
        Price.from_str("1.00000"),
        Price.from_str("1.00001"),
        Quantity.from_int(1),
        Quantity.from_int(2),
        1,
        2,
    )


def _make_trade(instrument_id: InstrumentId) -> object:
    return TradeTick(
        instrument_id,
        Price.from_str("1.00000"),
        Quantity.from_int(10),
        AggressorSide.BUY,
        TradeId("T-001"),
        1,
        2,
    )


def _make_bar(instrument_id: InstrumentId) -> object:
    bar_type = BarType.from_str(f"{instrument_id}-1-MINUTE-LAST-EXTERNAL")

    return Bar(
        bar_type,
        Price.from_str("1.00000"),
        Price.from_str("1.10000"),
        Price.from_str("0.90000"),
        Price.from_str("1.05000"),
        Quantity.from_int(10),
        1,
        2,
    )


def _make_book_deltas(instrument_id: InstrumentId) -> object:
    bid = BookOrder(OrderSide.BUY, Price.from_str("1.00000"), Quantity.from_int(1), 1)
    ask = BookOrder(OrderSide.SELL, Price.from_str("1.10000"), Quantity.from_int(2), 2)
    delta1 = OrderBookDelta(instrument_id, BookAction.ADD, bid, 0, 1, 1, 2)
    delta2 = OrderBookDelta(instrument_id, BookAction.ADD, ask, 0, 2, 1, 2)
    return OrderBookDeltas(instrument_id, [delta1, delta2])


def _make_option_greeks() -> object:
    instrument_id = InstrumentId.from_str("BTC-20240329-50000-C.DERIBIT")

    return OptionGreeks(
        instrument_id,
        0.5,
        0.1,
        0.2,
        -0.3,
        0.05,
        0.6,
        0.55,
        0.65,
        50_000.0,
        42.0,
        3,
        4,
    )


def _make_option_chain() -> object:
    series_id = OptionSeriesId.from_expiry("DERIBIT", "BTC", "USD", "2024-03-29")
    return OptionChainSlice(series_id, Price.from_str("50000.0"), 5, 6)


def _make_block() -> object:
    return Block(
        Blockchain.BASE,
        "0x1111111111111111111111111111111111111111111111111111111111111111",
        "0x0000000000000000000000000000000000000000000000000000000000000000",
        1,
        "0x0000000000000000000000000000000000000001",
        30_000_000,
        15_000_000,
        7,
    )


def _make_pool() -> object:
    chain = Chain(Blockchain.BASE, 8453)
    dex = _make_dex(chain)
    token0 = _make_token0(chain)
    token1 = _make_token1(chain)

    return Pool(
        chain=chain,
        dex=dex,
        address="0x0000000000000000000000000000000000000003",
        pool_identifier="0x0000000000000000000000000000000000000003",
        creation_block=1,
        token0=token0,
        token1=token1,
        fee=500,
        tick_spacing=10,
        ts_init=2,
    )


def _make_pool_swap(pool: object) -> object:
    return PoolSwap(
        chain=pool.chain,
        dex=pool.dex,
        instrument_id=pool.instrument_id,
        pool_identifier=pool.address,
        block=1,
        transaction_hash="0x3333333333333333333333333333333333333333333333333333333333333333",
        transaction_index=0,
        log_index=1,
        timestamp=10,
        sender="0x0000000000000000000000000000000000000004",
        receiver="0x0000000000000000000000000000000000000005",
        amount0="1",
        amount1="-2",
        sqrt_price_x96="79228162514264337593543950336",
        liquidity=100,
        tick=1,
    )


def _make_pool_liquidity_update(pool: object) -> object:
    return PoolLiquidityUpdate(
        chain=pool.chain,
        dex=pool.dex,
        pool_identifier=pool.address,
        instrument_id=pool.instrument_id,
        kind=PoolLiquidityUpdateType.MINT,
        block=1,
        transaction_hash="0x4444444444444444444444444444444444444444444444444444444444444444",
        transaction_index=0,
        log_index=1,
        sender=None,
        owner="0x0000000000000000000000000000000000000004",
        position_liquidity="10",
        amount0="1",
        amount1="2",
        tick_lower=-10,
        tick_upper=10,
        timestamp=10,
    )


def _make_pool_fee_collect(pool: object) -> object:
    return PoolFeeCollect(
        chain=pool.chain,
        dex=pool.dex,
        pool_identifier=pool.address,
        instrument_id=pool.instrument_id,
        block=1,
        transaction_hash="0x5555555555555555555555555555555555555555555555555555555555555555",
        transaction_index=0,
        log_index=1,
        owner="0x0000000000000000000000000000000000000004",
        amount0="1",
        amount1="2",
        tick_lower=-10,
        tick_upper=10,
        timestamp=10,
    )


def _make_pool_flash(pool: object) -> object:
    return PoolFlash(
        chain=pool.chain,
        dex=pool.dex,
        pool_identifier=pool.address,
        instrument_id=pool.instrument_id,
        block=1,
        transaction_hash="0x6666666666666666666666666666666666666666666666666666666666666666",
        transaction_index=0,
        log_index=1,
        sender="0x0000000000000000000000000000000000000004",
        recipient="0x0000000000000000000000000000000000000005",
        amount0="1",
        amount1="2",
        paid0="3",
        paid1="4",
        timestamp=10,
    )


def _make_dex(chain: object) -> object:
    return Dex(
        chain=chain,
        name="UniswapV3",
        factory="0x0000000000000000000000000000000000000fac",
        factory_creation_block=1,
        amm_type="CLAMM",
        pool_created_event="PoolCreated",
        swap_event="Swap",
        mint_event="Mint",
        burn_event="Burn",
        collect_event="Collect",
    )


def _make_token0(chain: object) -> object:
    return Token(
        chain=chain,
        address="0x0000000000000000000000000000000000000001",
        name="USD Coin",
        symbol="USDC",
        decimals=6,
    )


def _make_token1(chain: object) -> object:
    return Token(
        chain=chain,
        address="0x0000000000000000000000000000000000000002",
        name="Wrapped Ether",
        symbol="WETH",
        decimals=18,
    )


@pytest.mark.parametrize("fanout", [False, True], ids=["self_publication", "nested_fanout"])
def test_reentrant_signal_publication_preserves_callback_order(fanout: bool) -> None:
    """
    Deliver the outer publication to its recipients before the nested signal.
    """
    trace: list[str] = []

    class PublishingActor(DataActor):
        def on_start(self) -> None:
            self.subscribe_signal("reentry", priority=100)

        def on_signal(self, signal: Signal) -> None:
            trace.append(f"A:{signal.value}:enter")
            if signal.value == "outer":
                self.publish_signal("reentry", "inner", ts_event=2)
            trace.append(f"A:{signal.value}:exit")

    class ObservingActor(DataActor):
        def on_start(self) -> None:
            self.subscribe_signal("reentry", priority=10)

        def on_signal(self, signal: Signal) -> None:
            trace.append(f"B:{signal.value}:enter")
            trace.append(f"B:{signal.value}:exit")

    class InitialPublisher(DataActor):
        def on_start(self) -> None:
            self.publish_signal("reentry", "outer", ts_event=1)

    engine = BacktestEngine(BacktestEngineConfig(bypass_logging=True, run_analysis=False))
    actor = PublishingActor()
    engine.add_actor(actor)
    try:
        if fanout:
            observer = ObservingActor()
            engine.add_actor(observer)
        engine.add_actor(InitialPublisher())
        engine.run()

        names = ["A", "B"] if fanout else ["A"]
        expected = [
            f"{name}:{value}:{boundary}"
            for value in ("outer", "inner")
            for name in names
            for boundary in ("enter", "exit")
        ]
        assert trace == expected, f"Callback trace: {trace!r}"
    finally:
        engine.dispose()


@pytest.mark.parametrize("operation", ["subscribe_signal", "unsubscribe_signal"])
def test_signal_subscription_from_python_start_hook(operation: str) -> None:
    """
    Accept a signal subscription change from the start hook of a direct Python start.
    """
    results = []

    class SubscribingActor(DataActor):
        def on_start(self) -> None:
            results.append(getattr(self, operation)("reentry"))

    engine = BacktestEngine(BacktestEngineConfig(bypass_logging=True, run_analysis=False))
    actor = SubscribingActor()
    engine.add_actor(actor)
    try:
        actor.start()

        assert results == [None]
        assert actor.is_running()
    finally:
        engine.dispose()


@pytest.mark.parametrize("operation", ["subscribe_signal", "unsubscribe_signal"])
def test_signal_subscription_shared_borrow_conflict_names_operation(operation: str) -> None:
    """
    Report nested publication conflicts and allow the same operation after publication.
    """
    trace: list[str] = []

    class BorrowingActor(DataActor):
        def on_start(self) -> None:
            self.subscribe_signal("reentry")

        def on_signal(self, signal: Signal) -> None:
            trace.append(f"{signal.value}:enter")
            if signal.value == "outer":
                self.publish_signal("reentry", "inner", ts_event=2)
            else:
                try:
                    getattr(self, operation)("reentry")
                except RuntimeError as e:
                    trace.append(str(e))
            trace.append(f"{signal.value}:exit")

    engine = BacktestEngine(BacktestEngineConfig(bypass_logging=True, run_analysis=False))
    actor = BorrowingActor()
    engine.add_actor(actor)
    try:
        engine.run(streaming=True)
        actor.publish_signal("reentry", "outer", ts_event=1)

        assert trace == [
            "outer:enter",
            "inner:enter",
            f"Cannot modify Python actor during {operation}: it is already borrowed. "
            "Release existing borrows before accessing it mutably; "
            "callback reentry can cause this conflict",
            "inner:exit",
            "outer:exit",
        ]
        assert getattr(actor, operation)("reentry") is None
    finally:
        engine.dispose()


@pytest.mark.parametrize("component_type", [DataActor, Strategy])
@pytest.mark.parametrize("interval", [0, None, 1])
def test_option_chain_snapshot_interval_validation(
    component_type: type,
    interval: int | None,
) -> None:
    """
    Reject zero snapshot intervals and accept raw and positive intervals.
    """
    engine = BacktestEngine(BacktestEngineConfig(bypass_logging=True, run_analysis=False))
    component = component_type()
    if component_type is Strategy:
        engine.add_strategy(component)
    else:
        engine.add_actor(component)
    series_id = OptionSeriesId.from_expiry("DERIBIT", "BTC", "USD", "2027-03-26")
    try:
        engine.run(streaming=True)

        if interval == 0:
            with pytest.raises(ValueError, match="snapshot_interval_ms") as error:
                component.subscribe_option_chain(
                    series_id,
                    StrikeRange.fixed([]),
                    snapshot_interval_ms=interval,
                )
            assert str(error.value) == "invalid u64 for 'snapshot_interval_ms' not positive, was 0"
        else:
            assert (
                component.subscribe_option_chain(
                    series_id,
                    StrikeRange.fixed([]),
                    snapshot_interval_ms=interval,
                )
                is None
            )
    finally:
        engine.dispose()


@pytest.mark.parametrize("component_type", [DataActor, Strategy])
def test_option_chain_subscription_sources(component_type: type) -> None:
    """
    Accept independent leg and ATM sources with params last.
    """
    engine = BacktestEngine(BacktestEngineConfig(bypass_logging=True, run_analysis=False))
    component = component_type()
    if component_type is Strategy:
        engine.add_strategy(component)
    else:
        engine.add_actor(component)

    series_id = OptionSeriesId.from_expiry("DERIBIT", "BTC", "USD", "2027-03-26")
    instrument_id = InstrumentId.from_str("BTC-INDEX.DERIBIT")
    try:
        engine.run(streaming=True)
        component.subscribe_option_chain(
            series_id,
            StrikeRange.atm_relative(strikes_above=2, strikes_below=1),
            leg_source=OptionChainLegSource.TRADES,
            atm_reference=OptionChainReference.price(instrument_id, PriceType.INDEX),
            params={"greeks_convention": "BLACK_SCHOLES"},
        )

        signature = inspect.signature(component.subscribe_option_chain)
        assert tuple(signature.parameters) == OPTION_CHAIN_SUBSCRIPTION_PARAMETERS
        assert signature.parameters["leg_source"].kind is inspect.Parameter.KEYWORD_ONLY
        assert signature.parameters["params"].kind is inspect.Parameter.KEYWORD_ONLY
    finally:
        engine.dispose()


@pytest.mark.parametrize("wildcard", ["*", "?"])
@pytest.mark.parametrize("component_type", [DataActor, Strategy, ExecutionAlgorithm])
def test_custom_data_and_signal_wildcard_topics_raise_value_error(
    component_type: type,
    wildcard: str,
) -> None:
    """
    Reject wildcard topics in custom data and signal operations instead of panicking.
    """
    engine = BacktestEngine(BacktestEngineConfig(bypass_logging=True, run_analysis=False))
    component = component_type()
    if component_type is Strategy:
        engine.add_strategy(component)
    elif component_type is ExecutionAlgorithm:
        engine.add_exec_algorithm(component)
    else:
        engine.add_actor(component)

    wildcard_type = DataType(f"Custom{wildcard}Type")
    custom_data = nautilus_trader.model.CustomData(wildcard_type, Signal("sig", "1", 1, 1))
    try:
        engine.run(streaming=True)

        with pytest.raises(ValueError, match="invalid characters"):
            component.publish_data(wildcard_type, custom_data)

        with pytest.raises(ValueError, match="invalid characters"):
            component.publish_signal(f"bad{wildcard}signal", "1")

        if component_type is not ExecutionAlgorithm:
            with pytest.raises(ValueError, match="invalid characters"):
                component.subscribe_data(wildcard_type)

            with pytest.raises(ValueError, match="invalid characters"):
                component.unsubscribe_data(wildcard_type)
    finally:
        engine.dispose()
