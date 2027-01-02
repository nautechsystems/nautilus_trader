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
Test cache behavior.
"""

import pytest

from nautilus_trader.backtest import BacktestEngine
from nautilus_trader.common import Cache
from nautilus_trader.common import CacheConfig
from nautilus_trader.common import DataActor
from nautilus_trader.common import FifoCache
from nautilus_trader.config import BacktestEngineConfig
from nautilus_trader.config import DataActorConfig
from nautilus_trader.core import UUID4
from nautilus_trader.model import AccountId
from nautilus_trader.model import ActorId
from nautilus_trader.model import AggregationSource
from nautilus_trader.model import BarType
from nautilus_trader.model import ClientOrderId
from nautilus_trader.model import Currency
from nautilus_trader.model import CustomData
from nautilus_trader.model import DataType
from nautilus_trader.model import ExecAlgorithmId
from nautilus_trader.model import LiquiditySide
from nautilus_trader.model import Money
from nautilus_trader.model import OrderFilled
from nautilus_trader.model import OrderListId
from nautilus_trader.model import OrderSide
from nautilus_trader.model import OrderType
from nautilus_trader.model import Position
from nautilus_trader.model import PositionId
from nautilus_trader.model import PositionSide
from nautilus_trader.model import Price
from nautilus_trader.model import PriceType
from nautilus_trader.model import Quantity
from nautilus_trader.model import StrategyId
from nautilus_trader.model import TradeId
from nautilus_trader.model import TraderId
from nautilus_trader.model import Venue
from nautilus_trader.model import VenueOrderId
from nautilus_trader.model import YieldCurve
from tests.providers import TestInstrumentProvider


AUDUSD_SIM = TestInstrumentProvider.audusd_sim()
INSTRUMENT_ID = AUDUSD_SIM.id
VENUE = Venue("SIM")
ACCOUNT_ID = AccountId("SIM-001")
STRATEGY_ID = StrategyId("S-001")
CLIENT_ORDER_ID = ClientOrderId("O-001")
VENUE_ORDER_ID = VenueOrderId("VO-001")
EXEC_ALGORITHM_ID = ExecAlgorithmId("ALGO-001")
POSITION_ID = PositionId("P-001")
ORDER_LIST_ID = OrderListId("OL-001")
BAR_TYPE = BarType.from_str(f"{INSTRUMENT_ID}-1-MINUTE-LAST-EXTERNAL")
USD = Currency.from_str("USD")
EUR = Currency.from_str("EUR")
ORDER_SIDE = OrderSide.BUY
POSITION_SIDE = PositionSide.LONG

CACHE_NONE_CASES = [
    ("account", (ACCOUNT_ID,)),
    ("account_for_venue", (VENUE,)),
    ("account_id", (VENUE,)),
    ("bar", (BAR_TYPE, 1)),
    ("bars", (BAR_TYPE,)),
    ("client_id", (CLIENT_ORDER_ID,)),
    ("client_order_id", (VENUE_ORDER_ID,)),
    ("exec_spawn_total_filled_qty", (CLIENT_ORDER_ID, True)),
    ("exec_spawn_total_leaves_qty", (CLIENT_ORDER_ID, True)),
    ("exec_spawn_total_quantity", (CLIENT_ORDER_ID, True)),
    ("funding_rate", (INSTRUMENT_ID,)),
    ("funding_rates", (INSTRUMENT_ID,)),
    ("get", ("missing",)),
    ("get_mark_xrate", (USD, EUR)),
    ("get_xrate", (VENUE, USD, EUR, PriceType.MID)),
    ("index_price", (INSTRUMENT_ID,)),
    ("index_prices", (INSTRUMENT_ID,)),
    ("instrument", (INSTRUMENT_ID,)),
    ("instrument_close", (INSTRUMENT_ID,)),
    ("mark_price", (INSTRUMENT_ID,)),
    ("mark_prices", (INSTRUMENT_ID,)),
    ("order", (CLIENT_ORDER_ID,)),
    ("order_book", (INSTRUMENT_ID,)),
    ("order_list", (ORDER_LIST_ID,)),
    ("own_order_book", (INSTRUMENT_ID,)),
    ("pool", (INSTRUMENT_ID,)),
    ("pool_profiler", (INSTRUMENT_ID,)),
    ("position", (POSITION_ID,)),
    ("position_for_order", (CLIENT_ORDER_ID,)),
    ("position_id", (CLIENT_ORDER_ID,)),
    ("position_snapshot_bytes", (POSITION_ID,)),
    ("price", (INSTRUMENT_ID, PriceType.MID)),
    ("quote", (INSTRUMENT_ID, 1)),
    ("quotes", (INSTRUMENT_ID,)),
    ("strategy_id_for_order", (CLIENT_ORDER_ID,)),
    ("strategy_id_for_position", (POSITION_ID,)),
    ("synthetic", (INSTRUMENT_ID,)),
    ("top_of_book", (INSTRUMENT_ID,)),
    ("trade", (INSTRUMENT_ID, 1)),
    ("trades", (INSTRUMENT_ID,)),
    ("venue_order_id", (CLIENT_ORDER_ID,)),
]

CACHE_LIST_CASES = [
    ("bar_types", (AggregationSource.EXTERNAL,)),
    ("bar_types", (AggregationSource.EXTERNAL, INSTRUMENT_ID, PriceType.MID)),
    ("client_order_ids", ()),
    ("client_order_ids", (VENUE, INSTRUMENT_ID, STRATEGY_ID, ACCOUNT_ID)),
    ("client_order_ids_closed", ()),
    ("client_order_ids_closed", (VENUE, INSTRUMENT_ID, STRATEGY_ID, ACCOUNT_ID)),
    ("client_order_ids_emulated", ()),
    ("client_order_ids_emulated", (VENUE, INSTRUMENT_ID, STRATEGY_ID, ACCOUNT_ID)),
    ("client_order_ids_inflight", ()),
    ("client_order_ids_inflight", (VENUE, INSTRUMENT_ID, STRATEGY_ID, ACCOUNT_ID)),
    ("client_order_ids_open", ()),
    ("client_order_ids_open", (VENUE, INSTRUMENT_ID, STRATEGY_ID, ACCOUNT_ID)),
    ("exec_algorithm_ids", ()),
    ("instrument_ids", ()),
    ("instrument_ids", (VENUE,)),
    ("instruments", ()),
    ("instruments", (VENUE,)),
    ("order_lists", ()),
    ("order_lists", (VENUE, INSTRUMENT_ID, STRATEGY_ID, ACCOUNT_ID)),
    ("orders", ()),
    ("orders", (VENUE, INSTRUMENT_ID, STRATEGY_ID, ACCOUNT_ID, ORDER_SIDE)),
    ("orders_closed", ()),
    ("orders_closed", (VENUE, INSTRUMENT_ID, STRATEGY_ID, ACCOUNT_ID, ORDER_SIDE)),
    ("orders_emulated", ()),
    ("orders_emulated", (VENUE, INSTRUMENT_ID, STRATEGY_ID, ACCOUNT_ID, ORDER_SIDE)),
    ("orders_for_exec_algorithm", (EXEC_ALGORITHM_ID,)),
    (
        "orders_for_exec_algorithm",
        (EXEC_ALGORITHM_ID, VENUE, INSTRUMENT_ID, STRATEGY_ID, ACCOUNT_ID, ORDER_SIDE),
    ),
    ("orders_for_exec_spawn", (CLIENT_ORDER_ID,)),
    ("orders_for_position", (POSITION_ID,)),
    ("orders_inflight", ()),
    ("orders_inflight", (VENUE, INSTRUMENT_ID, STRATEGY_ID, ACCOUNT_ID, ORDER_SIDE)),
    ("orders_open", ()),
    ("orders_open", (VENUE, INSTRUMENT_ID, STRATEGY_ID, ACCOUNT_ID, ORDER_SIDE)),
    ("position_closed_ids", ()),
    ("position_closed_ids", (VENUE, INSTRUMENT_ID, STRATEGY_ID, ACCOUNT_ID)),
    ("position_ids", ()),
    ("position_ids", (VENUE, INSTRUMENT_ID, STRATEGY_ID, ACCOUNT_ID)),
    ("position_open_ids", ()),
    ("position_open_ids", (VENUE, INSTRUMENT_ID, STRATEGY_ID, ACCOUNT_ID)),
    ("position_snapshots", ()),
    ("position_snapshots", (POSITION_ID,)),
    ("position_snapshots", (POSITION_ID, ACCOUNT_ID)),
    ("positions", ()),
    ("positions", (VENUE, INSTRUMENT_ID, STRATEGY_ID, ACCOUNT_ID, POSITION_SIDE)),
    ("positions_closed", ()),
    ("positions_closed", (VENUE, INSTRUMENT_ID, STRATEGY_ID, ACCOUNT_ID, POSITION_SIDE)),
    ("positions_open", ()),
    ("positions_open", (VENUE, INSTRUMENT_ID, STRATEGY_ID, ACCOUNT_ID, POSITION_SIDE)),
    ("strategy_ids", ()),
    ("synthetic_ids", ()),
]

CACHE_FALSE_CASES = [
    ("has_bars", (BAR_TYPE,)),
    ("has_funding_rates", (INSTRUMENT_ID,)),
    ("has_index_prices", (INSTRUMENT_ID,)),
    ("has_instrument_close", (INSTRUMENT_ID,)),
    ("has_instrument_statuses", (INSTRUMENT_ID,)),
    ("has_mark_prices", (INSTRUMENT_ID,)),
    ("has_order_book", (INSTRUMENT_ID,)),
    ("has_quotes", (INSTRUMENT_ID,)),
    ("has_trades", (INSTRUMENT_ID,)),
    ("is_order_closed", (CLIENT_ORDER_ID,)),
    ("is_order_emulated", (CLIENT_ORDER_ID,)),
    ("is_order_inflight", (CLIENT_ORDER_ID,)),
    ("is_order_open", (CLIENT_ORDER_ID,)),
    ("is_order_pending_cancel_local", (CLIENT_ORDER_ID,)),
    ("is_position_closed", (POSITION_ID,)),
    ("is_position_open", (POSITION_ID,)),
    ("order_exists", (CLIENT_ORDER_ID,)),
    ("order_list_exists", (ORDER_LIST_ID,)),
    ("position_exists", (POSITION_ID,)),
]

CACHE_ZERO_CASES = [
    ("bar_count", (BAR_TYPE,)),
    ("book_update_count", (INSTRUMENT_ID,)),
    ("funding_rate_count", (INSTRUMENT_ID,)),
    ("index_price_count", (INSTRUMENT_ID,)),
    ("instrument_status_count", (INSTRUMENT_ID,)),
    ("mark_price_count", (INSTRUMENT_ID,)),
    ("orders_closed_count", ()),
    ("orders_closed_count", (VENUE, INSTRUMENT_ID, STRATEGY_ID, ACCOUNT_ID, ORDER_SIDE)),
    ("orders_emulated_count", ()),
    ("orders_emulated_count", (VENUE, INSTRUMENT_ID, STRATEGY_ID, ACCOUNT_ID, ORDER_SIDE)),
    ("orders_inflight_count", ()),
    ("orders_inflight_count", (VENUE, INSTRUMENT_ID, STRATEGY_ID, ACCOUNT_ID, ORDER_SIDE)),
    ("orders_open_count", ()),
    ("orders_open_count", (VENUE, INSTRUMENT_ID, STRATEGY_ID, ACCOUNT_ID, ORDER_SIDE)),
    ("orders_total_count", ()),
    ("orders_total_count", (VENUE, INSTRUMENT_ID, STRATEGY_ID, ACCOUNT_ID, ORDER_SIDE)),
    ("positions_closed_count", ()),
    ("positions_closed_count", (VENUE, INSTRUMENT_ID, STRATEGY_ID, ACCOUNT_ID, POSITION_SIDE)),
    ("positions_open_count", ()),
    ("positions_open_count", (VENUE, INSTRUMENT_ID, STRATEGY_ID, ACCOUNT_ID, POSITION_SIDE)),
    ("positions_total_count", ()),
    ("positions_total_count", (VENUE, INSTRUMENT_ID, STRATEGY_ID, ACCOUNT_ID, POSITION_SIDE)),
    ("quote_count", (INSTRUMENT_ID,)),
    ("trade_count", (INSTRUMENT_ID,)),
]


def test_fifo_cache_lifecycle() -> None:
    """
    Test fifo cache lifecycle.
    """
    cache = FifoCache()
    cache.add("a")
    cache.add("b")

    assert cache.capacity == 10000
    assert len(cache) == 2
    assert "a" in cache
    assert "b" in cache

    cache.remove("a")

    assert len(cache) == 1
    assert "a" not in cache
    assert "b" in cache

    cache.clear()

    assert len(cache) == 0


def test_cache_constructor_accepts_default_config() -> None:
    """
    Test cache constructor accepts default config.
    """
    assert isinstance(Cache(), Cache)


@pytest.mark.parametrize(
    ("method_name", "args"),
    [
        ("purge_order", (CLIENT_ORDER_ID,)),
        ("purge_position", (POSITION_ID,)),
        ("purge_closed_orders", (0, 0)),
        ("purge_closed_positions", (0, 0)),
        ("purge_account_events", (0, 0)),
    ],
)
def test_cache_database_purge_option_without_backing(
    method_name: str,
    args: tuple[object, ...],
) -> None:
    """
    Test purge options without a backing database.
    """
    cache = Cache()

    result = getattr(cache, method_name)(*args, purge_from_database=True)

    assert result is None
    assert cache.orders_total_count() == 0
    assert cache.positions_total_count() == 0


@pytest.mark.parametrize(("method_name", "args"), CACHE_NONE_CASES)
def test_cache_empty_methods_return_none(method_name: str, args: tuple[object, ...]) -> None:
    """
    Test cache empty methods return none.
    """
    cache = Cache()

    result = getattr(cache, method_name)(*args)

    assert result is None


@pytest.mark.parametrize(("method_name", "args"), CACHE_LIST_CASES)
def test_cache_empty_methods_return_empty_list(method_name: str, args: tuple[object, ...]) -> None:
    """
    Test cache empty methods return empty list.
    """
    cache = Cache()

    result = getattr(cache, method_name)(*args)

    assert result == []


@pytest.mark.parametrize(("method_name", "args"), CACHE_FALSE_CASES)
def test_cache_empty_methods_return_false(method_name: str, args: tuple[object, ...]) -> None:
    """
    Test cache empty methods return false.
    """
    cache = Cache()

    result = getattr(cache, method_name)(*args)

    assert result is False


@pytest.mark.parametrize(("method_name", "args"), CACHE_ZERO_CASES)
def test_cache_empty_methods_return_zero(method_name: str, args: tuple[object, ...]) -> None:
    """
    Test cache empty methods return zero.
    """
    cache = Cache()

    result = getattr(cache, method_name)(*args)

    assert result == 0


def test_cache_add_get_reset_and_dispose() -> None:
    """
    Test cache add get reset and dispose.
    """
    cache = Cache()

    assert cache.get("missing") is None

    cache.add("key", [1, 2, 3])

    assert cache.get("key") == b"\x01\x02\x03"

    cache.reset()

    assert cache.get("key") is None

    cache.dispose()


def _make_position(position_id: str = "P-SNAP-1", account_id: str = "SIM-000") -> Position:
    fill = OrderFilled(
        trader_id=TraderId("TESTER-001"),
        strategy_id=StrategyId("S-001"),
        instrument_id=AUDUSD_SIM.id,
        client_order_id=ClientOrderId("O-SNAP-1"),
        venue_order_id=VenueOrderId("VO-SNAP-1"),
        account_id=AccountId(account_id),
        trade_id=TradeId("T-SNAP-1"),
        order_side=OrderSide.BUY,
        order_type=OrderType.MARKET,
        last_qty=Quantity.from_int(100_000),
        last_px=Price.from_str("1.00000"),
        currency=AUDUSD_SIM.quote_currency,
        liquidity_side=LiquiditySide.TAKER,
        event_id=UUID4(),
        ts_event=0,
        ts_init=0,
        reconciliation=False,
        position_id=PositionId(position_id),
        commission=Money.from_str("2.00 USD"),
    )

    return Position(instrument=AUDUSD_SIM, fill=fill)


def test_cache_position_snapshots_round_trip() -> None:
    """
    Test cache position snapshots round trip.
    """
    cache = Cache()
    position = _make_position()

    cache.snapshot_position(position)
    cache.snapshot_position(position)
    cache.snapshot_position(position)

    # Each call produces a distinct frame, not a concatenated blob
    frames = cache.position_snapshot_bytes(position.id)
    assert frames is not None
    assert len(frames) == 3
    for frame in frames:
        assert isinstance(frame, bytes)
        assert frame.startswith(b"{")
        assert frame.endswith(b"}")

    # All three snapshots deserialize back to Position objects
    snapshots = cache.position_snapshots(position.id)
    assert len(snapshots) == 3
    source_account_id = position.to_dict()["account_id"]

    for snapshot in snapshots:
        assert isinstance(snapshot, Position)
        assert snapshot.instrument_id == position.instrument_id
        assert snapshot.to_dict()["account_id"] == source_account_id
        # Snapshot IDs are derived from the source id with a UUID suffix
        assert str(snapshot.id).startswith(f"{position.id}-")
        assert snapshot.id != position.id

    assert len({str(s.id) for s in snapshots}) == 3


def test_cache_position_snapshots_account_filter() -> None:
    """
    Test cache position snapshots account filter.
    """
    cache = Cache()
    sim_position = _make_position(position_id="P-SIM", account_id="SIM-000")
    other_position = _make_position(position_id="P-OTHER", account_id="OTHER-000")

    cache.snapshot_position(sim_position)
    cache.snapshot_position(other_position)

    all_snapshots = cache.position_snapshots()
    assert len(all_snapshots) == 2

    sim_only = cache.position_snapshots(None, AccountId("SIM-000"))
    assert len(sim_only) == 1
    assert sim_only[0].to_dict()["account_id"] == "SIM-000"

    missing = cache.position_snapshots(None, AccountId("MISSING-000"))
    assert missing == []


def test_custom_data_history_uses_data_capacity_and_insertion_order() -> None:
    """
    Retain the last two insertions through the Python cache bindings.
    """
    cache = Cache(CacheConfig(data_capacity=2))
    data_type = DataType("YieldCurve", {"curve_name": "USD"})
    data = [
        CustomData(data_type, YieldCurve("USD", [0.0], [rate], ts, ts))
        for rate, ts in [(0.03, 30), (0.01, 10), (0.02, 20)]
    ]
    assert cache.custom_data(data_type) is None
    assert cache.custom_data_at_index(data_type, 0) is None
    assert cache.custom_data_history(data_type) == []
    for item in data:
        cache.add_custom_data(item)

    assert cache.custom_data(data_type) == data[2]
    assert cache.custom_data_at_index(data_type, 0) == data[2]
    assert cache.custom_data_at_index(data_type, 1) == data[1]
    assert cache.custom_data_at_index(data_type, 2) is None
    assert cache.custom_data_history(data_type) == [data[2], data[1]]
    with pytest.raises(OverflowError):
        cache.custom_data_at_index(data_type, -1)

    cache.reset()

    assert cache.custom_data(data_type) is None
    assert cache.custom_data_history(data_type) == []


def test_cache_custom_data_eviction_allows_finalizer_reentry() -> None:
    """
    Drop evicted custom data outside the cache borrow so finalizers do not panic.
    """
    cache = Cache(CacheConfig(data_capacity=1))
    data_type = DataType("EvictedPayload")
    finalizer_ran = False
    finalizer_error: BaseException | None = None

    class Payload:
        ts_event = 1
        ts_init = 1

        def __del__(self) -> None:
            nonlocal finalizer_ran, finalizer_error
            try:
                _ = cache.instruments()
            except BaseException as e:
                finalizer_error = e
            else:
                finalizer_ran = True

    cache.add_custom_data(CustomData(data_type, Payload()))
    cache.add_custom_data(CustomData(data_type, YieldCurve("USD", [0.0], [0.01], 2, 2)))

    assert finalizer_error is None
    assert finalizer_ran is True


@pytest.mark.parametrize("method", ["reset", "dispose"])
def test_engine_cache_clear_allows_custom_data_finalizer_reentry(method: str) -> None:
    """
    Drop custom data outside the cache borrow so finalizers do not panic.
    """
    engine = BacktestEngine(BacktestEngineConfig(bypass_logging=True, run_analysis=False))
    cache = engine.cache
    finalizer_ran = False
    finalizer_error: BaseException | None = None
    registered_actor_id = ActorId("FINALIZER-ACTOR-001")

    class Payload:
        ts_event = 1
        ts_init = 1

        def __del__(self) -> None:
            nonlocal finalizer_ran, finalizer_error
            try:
                _ = cache.instruments()
                engine.add_actor(DataActor(DataActorConfig(actor_id=registered_actor_id)))
            except BaseException as e:
                finalizer_error = e
            else:
                finalizer_ran = True

    try:
        cache.add_custom_data(CustomData(DataType("Payload"), Payload()))
        getattr(cache, method)()

        assert finalizer_error is None
        assert finalizer_ran is True
    finally:
        engine.dispose()
