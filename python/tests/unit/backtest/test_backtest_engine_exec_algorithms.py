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
Test backtest engine exec algorithms behavior.
"""

import inspect
import re
from typing import Self

import pytest

from nautilus_trader.backtest import BacktestEngine
from nautilus_trader.backtest import BacktestEngineConfig
from nautilus_trader.common import ComponentState
from nautilus_trader.common import DataActor
from nautilus_trader.common import DataActorConfig
from nautilus_trader.core import UUID4
from nautilus_trader.model import ActorId
from nautilus_trader.model import ClientOrderId
from nautilus_trader.model import CustomData
from nautilus_trader.model import DataType
from nautilus_trader.model import ExecAlgorithmId
from nautilus_trader.model import InstrumentId
from nautilus_trader.model import MarketOrder
from nautilus_trader.model import OrderDenied
from nautilus_trader.model import OrderSide
from nautilus_trader.model import OrderStatus
from nautilus_trader.model import Price
from nautilus_trader.model import Quantity
from nautilus_trader.model import StrategyId
from nautilus_trader.model import TimeInForce
from nautilus_trader.model import TraderId
from nautilus_trader.trading import ExecutionAlgorithm
from nautilus_trader.trading import ExecutionAlgorithmConfig
from nautilus_trader.trading import ImportableExecutionAlgorithmConfig
from nautilus_trader.trading import SplitAlgorithm
from nautilus_trader.trading import TwapAlgorithm


DATA_PUBLISHING_REGISTRATION_ERROR = "ExecutionAlgorithm must be registered before publishing data"


class RequiredConfigBacktestExecutionAlgorithmConfig(DataActorConfig):
    """
    Collect required config backtest execution algorithm config tests.
    """

    def __init__(
        self,
        exec_algorithm_id: str,
        actor_id: object = None,
        log_events: bool = True,
        log_commands: bool = True,
    ) -> None:
        """
        Initialize the instance.
        """
        self.actor_id = actor_id
        self.exec_algorithm_id = exec_algorithm_id
        self.log_events = log_events
        self.log_commands = log_commands


class RequiredConfigBacktestExecutionAlgorithm(DataActor):
    """
    Collect required config backtest execution algorithm tests.
    """

    received_exec_algorithm_id: str | None = None

    def __init__(self, config: RequiredConfigBacktestExecutionAlgorithmConfig) -> None:
        """
        Initialize the instance.
        """
        super().__init__()
        type(self).received_exec_algorithm_id = config.exec_algorithm_id


class CustomExecutionAlgorithmConfig(ExecutionAlgorithmConfig):
    """
    Collect custom execution algorithm config tests.
    """

    def __init__(
        self,
        horizon_secs: str,
        interval_secs: str,
        **_kwargs: object,
    ) -> None:
        """
        Initialize the instance.
        """
        self.horizon_secs = horizon_secs
        self.interval_secs = interval_secs


class CustomExecutionAlgorithm(ExecutionAlgorithm):
    """
    Collect custom execution algorithm tests.
    """

    received_config: CustomExecutionAlgorithmConfig | None = None

    def __init__(self, config: CustomExecutionAlgorithmConfig) -> None:
        """
        Initialize the instance.
        """
        super().__init__(config)
        type(self).received_config = config


class HyphenatedSpawnConfig(ExecutionAlgorithmConfig):
    """
    Default to hyphenated spawn IDs while allowing explicit automatic mode.
    """

    def __new__(
        cls,
        exec_algorithm_id: ExecAlgorithmId | str,
        use_hyphens_in_client_order_ids: bool | None = True,
        log_events: bool = True,
        log_commands: bool = True,
    ) -> Self:
        """
        Create a config with a subclass-specific hyphen default.
        """
        return super().__new__(
            cls,
            exec_algorithm_id=exec_algorithm_id,
            use_hyphens_in_client_order_ids=use_hyphens_in_client_order_ids,
            log_events=log_events,
            log_commands=log_commands,
        )


class FixedSpawnConfig(ExecutionAlgorithmConfig):
    """
    Require an algorithm ID and accept the logging options.
    """

    def __new__(
        cls,
        exec_algorithm_id: ExecAlgorithmId | str,
        log_events: bool = True,
        log_commands: bool = True,
    ) -> Self:
        """
        Construct the config with the inherited spawn format.
        """
        return super().__new__(
            cls,
            exec_algorithm_id=exec_algorithm_id,
            log_events=log_events,
            log_commands=log_commands,
        )


class SubclassInitExecutionAlgorithm(ExecutionAlgorithm):
    """
    Construct the algorithm config in __init__ if none is supplied.
    """

    last_instance: "SubclassInitExecutionAlgorithm | None" = None

    def __init__(self, config: ExecutionAlgorithmConfig | None = None) -> None:
        """
        Apply a config constructed by the subclass or supplied by the loader.
        """
        if config is None:
            config = HyphenatedSpawnConfig(exec_algorithm_id=ExecAlgorithmId("SUBCLASS-INIT"))
        super().__init__(config)
        type(self).last_instance = self


class FirstDefaultExecutionAlgorithm(ExecutionAlgorithm):
    """
    Collect first default execution algorithm tests.
    """


class SecondDefaultExecutionAlgorithm(ExecutionAlgorithm):
    """
    Collect second default execution algorithm tests.
    """


def _custom_data() -> object:
    class Payload:
        """
        Collect payload tests.
        """

        ts_event = 3
        ts_init = 4

    return CustomData(DataType("Payload"), Payload())


def _data_publishing_registration_cases() -> object:
    custom_data = _custom_data()

    return [
        ("publish_data", (custom_data.data_type, custom_data)),
        ("publish_signal", ("risk", "value")),
    ]


class NonForwardingExecutionAlgorithm(ExecutionAlgorithm):
    """
    Collect non forwarding execution algorithm tests.
    """

    def __init__(self, _config: object) -> None:
        """
        Initialize the instance.
        """
        super().__init__()


class InternalConfigExecutionAlgorithm(ExecutionAlgorithm):
    """
    Collect internal config execution algorithm tests.
    """

    def __init__(self) -> None:
        """
        Initialize the instance.
        """
        super().__init__(
            ExecutionAlgorithmConfig(
                exec_algorithm_id=ExecAlgorithmId("INTERNAL-CONFIG"),
            ),
        )


class InternalActorIdExecutionAlgorithm(ExecutionAlgorithm):
    """
    Collect internal actor id execution algorithm tests.
    """

    def __init__(self) -> None:
        """
        Initialize the instance.
        """
        super().__init__(
            DataActorConfig(
                actor_id=ActorId("INTERNAL-ACTOR-ID"),
            ),
        )


@pytest.mark.parametrize(
    ("method_name", "parameter_names"),
    [
        ("execute", ["self", "command"]),
        ("on_order", ["self", "order"]),
        ("on_order_list", ["self", "order_list", "orders"]),
        ("on_order_event", ["self", "event"]),
        ("on_order_initialized", ["self", "event"]),
        ("on_order_denied", ["self", "event"]),
        ("on_order_emulated", ["self", "event"]),
        ("on_order_released", ["self", "event"]),
        ("on_order_submitted", ["self", "event"]),
        ("on_order_rejected", ["self", "event"]),
        ("on_order_accepted", ["self", "event"]),
        ("on_order_canceled", ["self", "event"]),
        ("on_order_expired", ["self", "event"]),
        ("on_order_triggered", ["self", "event"]),
        ("on_order_pending_update", ["self", "event"]),
        ("on_order_pending_cancel", ["self", "event"]),
        ("on_order_modify_denied", ["self", "event"]),
        ("on_order_modify_rejected", ["self", "event"]),
        ("on_order_cancel_denied", ["self", "event"]),
        ("on_order_cancel_rejected", ["self", "event"]),
        ("on_order_updated", ["self", "event"]),
        ("on_order_filled", ["self", "event"]),
        ("on_position_event", ["self", "event"]),
        ("on_position_opened", ["self", "event"]),
        ("on_position_changed", ["self", "event"]),
        ("on_position_closed", ["self", "event"]),
        (
            "spawn_market",
            [
                "self",
                "primary",
                "quantity",
                "time_in_force",
                "reduce_only",
                "tags",
                "reduce_primary",
            ],
        ),
        (
            "spawn_limit",
            [
                "self",
                "primary",
                "quantity",
                "price",
                "time_in_force",
                "expire_time",
                "post_only",
                "reduce_only",
                "display_qty",
                "emulation_trigger",
                "tags",
                "reduce_primary",
            ],
        ),
        (
            "spawn_market_to_limit",
            [
                "self",
                "primary",
                "quantity",
                "time_in_force",
                "expire_time",
                "reduce_only",
                "display_qty",
                "emulation_trigger",
                "tags",
                "reduce_primary",
            ],
        ),
        ("deny_order", ["self", "order", "reason"]),
        ("submit_order", ["self", "order", "position_id", "client_id"]),
        ("modify_order", ["self", "order", "quantity", "price", "trigger_price", "client_id"]),
        ("modify_order_in_place", ["self", "order", "quantity", "price", "trigger_price"]),
        ("cancel_order", ["self", "order", "client_id"]),
        ("publish_data", ["self", "data_type", "data"]),
        ("publish_signal", ["self", "name", "value", "ts_event"]),
        ("subscribe_signal", ["self", "name", "priority"]),
        ("subscribe_component_state", ["self", "component_id", "priority"]),
        ("subscribe_queue_state", ["self", "channel", "priority"]),
        ("subscribe_socket_state", ["self", "client_id", "endpoint", "priority"]),
        ("unsubscribe_signal", ["self", "name"]),
        ("unsubscribe_component_state", ["self", "component_id"]),
        ("unsubscribe_queue_state", ["self", "channel"]),
        ("unsubscribe_socket_state", ["self", "client_id", "endpoint"]),
        ("on_signal", ["self", "signal"]),
        ("on_component_state", ["self", "event"]),
        ("on_queue_state", ["self", "event"]),
        ("on_socket_state", ["self", "event"]),
        ("to_importable_config", ["self"]),
        ("is_ready", ["self"]),
        ("is_running", ["self"]),
        ("is_stopped", ["self"]),
        ("is_disposed", ["self"]),
        ("is_degraded", ["self"]),
        ("is_faulted", ["self"]),
        ("start", ["self"]),
        ("stop", ["self"]),
        ("resume", ["self"]),
        ("reset", ["self"]),
        ("dispose", ["self"]),
        ("degrade", ["self"]),
        ("fault", ["self"]),
    ],
)
def test_execution_algorithm_authoring_surface_parameters(
    method_name: str,
    parameter_names: object,
) -> None:
    """
    Test execution algorithm authoring surface parameters.
    """
    method = getattr(ExecutionAlgorithm, method_name)

    assert list(inspect.signature(method).parameters) == parameter_names


@pytest.mark.parametrize(
    "method_name",
    ["subscribe_component_state", "subscribe_queue_state", "subscribe_socket_state"],
)
def test_execution_algorithm_state_subscription_priority_defaults_to_none(method_name: str) -> None:
    """
    Test execution algorithm state subscription priority defaults to none.
    """
    signature = inspect.signature(getattr(ExecutionAlgorithm, method_name))

    assert signature.parameters["priority"].default is None


@pytest.mark.parametrize(
    "attribute",
    [
        "greeks",
        "msgbus",
        "registered_indicators",
        "register_indicator",
        "subscribe_data",
        "unsubscribe_data",
        "on_data",
        "subscribe_instruments",
        "subscribe_quotes",
        "subscribe_trades",
        "subscribe_bars",
        "register",
    ],
)
def test_execution_algorithm_keeps_routed_order_surface(attribute: object) -> None:
    """
    Test execution algorithm keeps routed order surface.
    """
    assert not hasattr(ExecutionAlgorithm, attribute)


def test_execution_algorithm_pre_registration_surface() -> None:
    """
    Test execution algorithm pre registration surface.
    """
    exec_algorithm = ExecutionAlgorithm(
        ExecutionAlgorithmConfig(exec_algorithm_id=ExecAlgorithmId("PY-PRE-REGISTRATION")),
    )

    assert exec_algorithm.state == ComponentState.PRE_INITIALIZED
    assert exec_algorithm.is_registered() is False
    assert exec_algorithm.is_ready() is False
    assert exec_algorithm.is_running() is False
    assert exec_algorithm.is_stopped() is False
    assert exec_algorithm.is_disposed() is False
    assert exec_algorithm.is_degraded() is False
    assert exec_algorithm.is_faulted() is False

    with pytest.raises(RuntimeError, match="registered with a trader"):
        _ = exec_algorithm.portfolio

    with pytest.raises(RuntimeError, match="ExecutionAlgorithm not registered"):
        exec_algorithm.deny_order(
            create_market_order(),
            "VALIDATION_FAILED: invalid Python execution schedule",
        )


@pytest.mark.parametrize(
    ("method_name", "args"),
    [
        ("subscribe_signal", ("risk",)),
        ("subscribe_component_state", ()),
        ("subscribe_queue_state", ()),
        ("subscribe_socket_state", ()),
        ("unsubscribe_signal", ("risk",)),
        ("unsubscribe_component_state", ()),
        ("unsubscribe_queue_state", ()),
        ("unsubscribe_socket_state", ()),
    ],
)
def test_execution_algorithm_subscriptions_require_registration(
    method_name: str,
    args: tuple[object, ...],
) -> None:
    """
    Test execution algorithm subscriptions require registration.
    """
    exec_algorithm = ExecutionAlgorithm(
        ExecutionAlgorithmConfig(exec_algorithm_id=ExecAlgorithmId("PY-PRE-REGISTRATION")),
    )

    with pytest.raises(RuntimeError) as exc_info:
        getattr(exec_algorithm, method_name)(*args)

    assert (
        str(exc_info.value) == "ExecutionAlgorithm must be registered before managing subscriptions"
    )


@pytest.mark.parametrize(
    ("method_name", "args"),
    _data_publishing_registration_cases(),
)
def test_execution_algorithm_data_publishing_requires_registration(
    method_name: str,
    args: tuple[object, ...],
) -> None:
    """
    Test execution algorithm data publishing requires registration.
    """
    exec_algorithm = ExecutionAlgorithm(
        ExecutionAlgorithmConfig(exec_algorithm_id=ExecAlgorithmId("PY-PRE-REGISTRATION")),
    )

    with pytest.raises(RuntimeError) as exc_info:
        getattr(exec_algorithm, method_name)(*args)

    assert str(exc_info.value) == DATA_PUBLISHING_REGISTRATION_ERROR


def test_execution_algorithm_registration_precedes_publish_signal_conversion() -> None:
    """
    Test execution algorithm registration precedes publish signal conversion.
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

    exec_algorithm = ExecutionAlgorithm(
        ExecutionAlgorithmConfig(exec_algorithm_id=ExecAlgorithmId("PY-PRE-REGISTRATION")),
    )

    with pytest.raises(RuntimeError) as exc_info:
        exec_algorithm.publish_signal("risk", InvalidSignalValue())

    assert str(exc_info.value) == DATA_PUBLISHING_REGISTRATION_ERROR


def test_execution_algorithm_data_publishing_succeeds_when_registered() -> None:
    """
    Test execution algorithm data publishing succeeds when registered.
    """
    engine = BacktestEngine(BacktestEngineConfig(bypass_logging=True, run_analysis=False))

    exec_algorithm = ExecutionAlgorithm(
        ExecutionAlgorithmConfig(exec_algorithm_id=ExecAlgorithmId("PY-PUBLISH")),
    )

    custom_data = _custom_data()
    engine.add_exec_algorithm(exec_algorithm)

    try:
        assert exec_algorithm.publish_data(custom_data.data_type, custom_data) is None
        assert exec_algorithm.publish_signal("risk", "value") is None
    finally:
        engine.dispose()


@pytest.mark.parametrize(
    "method_name",
    ["start", "stop", "resume", "reset", "dispose", "degrade", "fault"],
)
def test_execution_algorithm_lifecycle_methods_reject_pre_initialized_state(
    method_name: str,
) -> None:
    """
    Test execution algorithm lifecycle methods reject pre initialized state.
    """
    exec_algorithm = ExecutionAlgorithm(
        ExecutionAlgorithmConfig(exec_algorithm_id=ExecAlgorithmId("PY-LIFECYCLE")),
    )

    with pytest.raises(RuntimeError, match="Invalid state trigger PRE_INITIALIZED"):
        getattr(exec_algorithm, method_name)()


def test_execution_algorithm_config_defaults() -> None:
    """
    Test execution algorithm config defaults.
    """
    config = ExecutionAlgorithmConfig()

    assert config.exec_algorithm_id is None
    assert config.log_events is True
    assert config.log_commands is True
    assert config.use_hyphens_in_client_order_ids is None


def test_execution_algorithm_config_supports_custom_fields() -> None:
    """
    Test execution algorithm config supports custom fields.
    """
    config = CustomExecutionAlgorithmConfig(
        horizon_secs="73.5",
        interval_secs="2.25",
        exec_algorithm_id=ExecAlgorithmId("CUSTOM-CONFIG"),
        log_events=False,
        log_commands=True,
    )

    assert config.exec_algorithm_id == ExecAlgorithmId("CUSTOM-CONFIG")
    assert config.horizon_secs == "73.5"
    assert config.interval_secs == "2.25"
    assert config.log_events is False
    assert config.log_commands is True


def test_execution_algorithm_to_importable_config_round_trips_custom_config() -> None:
    """
    Test execution algorithm to importable config round trips custom config.
    """
    CustomExecutionAlgorithm.received_config = None

    config = CustomExecutionAlgorithmConfig(
        horizon_secs="91.5",
        interval_secs="3.75",
        exec_algorithm_id=ExecAlgorithmId("IMPORTABLE-CONFIG"),
        log_events=False,
        log_commands=True,
    )

    exec_algorithm = CustomExecutionAlgorithm(config)

    importable = exec_algorithm.to_importable_config()

    assert importable.exec_algorithm_path == (
        "tests.unit.backtest.test_backtest_engine_exec_algorithms:CustomExecutionAlgorithm"
    )
    assert importable.config_path == (
        "tests.unit.backtest.test_backtest_engine_exec_algorithms:CustomExecutionAlgorithmConfig"
    )
    assert importable.config == {
        "exec_algorithm_id": "IMPORTABLE-CONFIG",
        "horizon_secs": "91.5",
        "interval_secs": "3.75",
        "log_commands": True,
        "log_events": False,
        "use_hyphens_in_client_order_ids": None,
    }

    engine = BacktestEngine(BacktestEngineConfig(bypass_logging=True, run_analysis=False))
    engine.add_exec_algorithm_from_config(importable)

    received = CustomExecutionAlgorithm.received_config
    assert received is not None
    assert received.exec_algorithm_id == ExecAlgorithmId("IMPORTABLE-CONFIG")
    assert received.horizon_secs == "91.5"
    assert received.interval_secs == "3.75"
    assert received.log_events is False
    assert received.log_commands is True
    engine.dispose()


@pytest.mark.parametrize(
    ("use_hyphens", "fixed_signature"),
    [(True, False), (None, False), (None, True)],
    ids=["hyphenated", "explicit-auto", "fixed-signature"],
)
def test_execution_algorithm_subclass_config_in_init_survives_round_trip(
    use_hyphens: bool | None,
    fixed_signature: bool,
) -> None:
    """
    Preserve the spawn format when an algorithm is exported and reloaded.
    """
    if fixed_signature:
        config = FixedSpawnConfig(
            exec_algorithm_id=ExecAlgorithmId("SUBCLASS-INIT"),
            log_events=False,
        )

        algorithm = SubclassInitExecutionAlgorithm(config)
    elif use_hyphens is True:
        algorithm = SubclassInitExecutionAlgorithm()
    else:
        config = HyphenatedSpawnConfig(
            exec_algorithm_id=ExecAlgorithmId("SUBCLASS-INIT"),
            use_hyphens_in_client_order_ids=None,
        )

        algorithm = SubclassInitExecutionAlgorithm(config)

    primary_id = "O202611200910100010002"
    primary = create_market_order(primary_id)
    quantity = Quantity.from_int(10)
    engine = BacktestEngine(BacktestEngineConfig(bypass_logging=True, run_analysis=False))

    try:
        engine.add_exec_algorithm(algorithm)
        original = algorithm.spawn_market(primary, quantity, reduce_primary=False)
        importable = algorithm.to_importable_config()

        engine.clear_exec_algorithms()
        engine.add_exec_algorithm_from_config(importable)
        loaded = SubclassInitExecutionAlgorithm.last_instance
        assert isinstance(loaded, SubclassInitExecutionAlgorithm)
        assert loaded is not algorithm
        restored = loaded.spawn_market(primary, quantity, reduce_primary=False)

        expected_config: dict[str, object] = {
            "exec_algorithm_id": "SUBCLASS-INIT",
            "log_events": not fixed_signature,
            "log_commands": True,
        }

        if not fixed_signature:
            expected_config["use_hyphens_in_client_order_ids"] = use_hyphens

        assert importable.config == expected_config
        assert loaded.to_importable_config().config == expected_config
        assert original.exec_spawn_id == ClientOrderId(primary_id)
        assert restored.exec_spawn_id == original.exec_spawn_id
        assert restored.client_order_id == original.client_order_id
        if use_hyphens is True:
            assert original.client_order_id == ClientOrderId(f"{primary_id}-E1")
        else:
            assert re.fullmatch(
                r"[0-9a-f]{12}8[0-9a-f]{3}[89ab][0-9a-f]{15}",
                str(original.client_order_id),
            )
    finally:
        SubclassInitExecutionAlgorithm.last_instance = None
        engine.dispose()


def test_execution_algorithm_to_importable_config_round_trips_without_config() -> None:
    """
    Test execution algorithm to importable config round trips without config.
    """
    exec_algorithm = FirstDefaultExecutionAlgorithm()

    importable = exec_algorithm.to_importable_config()

    assert importable.exec_algorithm_path == (
        "tests.unit.backtest.test_backtest_engine_exec_algorithms:FirstDefaultExecutionAlgorithm"
    )
    assert importable.config_path == ""
    assert importable.config == {}

    engine = BacktestEngine(BacktestEngineConfig(bypass_logging=True, run_analysis=False))
    engine.add_exec_algorithm_from_config(importable)

    with pytest.raises(
        RuntimeError,
        match="'FirstDefaultExecutionAlgorithm' is already registered",
    ):
        engine.add_exec_algorithm_from_config(importable)
    engine.dispose()


def test_execution_algorithm_config_with_explicit_values() -> None:
    """
    Test execution algorithm config with explicit values.
    """
    config = ExecutionAlgorithmConfig(
        exec_algorithm_id=ExecAlgorithmId("TWAP-001"),
        use_hyphens_in_client_order_ids=False,
        log_events=False,
        log_commands=False,
    )

    assert list(inspect.signature(ExecutionAlgorithmConfig).parameters) == [
        "exec_algorithm_id",
        "use_hyphens_in_client_order_ids",
        "log_events",
        "log_commands",
        "_kwargs",
    ]
    assert config.exec_algorithm_id == ExecAlgorithmId("TWAP-001")
    assert config.use_hyphens_in_client_order_ids is False
    assert config.log_events is False
    assert config.log_commands is False


def test_execution_algorithm_derives_default_id_from_runtime_class() -> None:
    """
    Test execution algorithm derives default id from runtime class.
    """
    base = ExecutionAlgorithm()
    first = FirstDefaultExecutionAlgorithm()

    second = SecondDefaultExecutionAlgorithm(
        ExecutionAlgorithmConfig(exec_algorithm_id=None),
    )

    assert base.exec_algorithm_id == ExecAlgorithmId("ExecutionAlgorithm")
    assert first.exec_algorithm_id == ExecAlgorithmId("FirstDefaultExecutionAlgorithm")
    assert second.exec_algorithm_id == ExecAlgorithmId("SecondDefaultExecutionAlgorithm")


def test_execution_algorithm_preserves_explicit_id_without_forwarding_config() -> None:
    """
    Test execution algorithm preserves explicit id without forwarding config.
    """
    exec_algorithm_id = ExecAlgorithmId("NON-FORWARDING")

    exec_algorithm = NonForwardingExecutionAlgorithm(
        ExecutionAlgorithmConfig(exec_algorithm_id=exec_algorithm_id),
    )

    assert exec_algorithm.exec_algorithm_id == exec_algorithm_id


def test_execution_algorithm_preserves_explicit_id_created_inside_subclass() -> None:
    """
    Test execution algorithm preserves explicit id created inside subclass.
    """
    exec_algorithm = InternalConfigExecutionAlgorithm()

    assert exec_algorithm.exec_algorithm_id == ExecAlgorithmId("INTERNAL-CONFIG")


def test_execution_algorithm_uses_actor_id_created_inside_subclass() -> None:
    """
    Test execution algorithm uses actor id created inside subclass.
    """
    exec_algorithm = InternalActorIdExecutionAlgorithm()

    assert exec_algorithm.exec_algorithm_id == ExecAlgorithmId("INTERNAL-ACTOR-ID")


def test_execution_algorithm_rejects_non_ascii_derived_id() -> None:
    """
    Test execution algorithm rejects non ascii derived id.
    """
    non_ascii_algorithm = type("Strategy\u00e9", (ExecutionAlgorithm,), {})

    with pytest.raises(ValueError, match="non-ASCII char"):
        non_ascii_algorithm()


def test_add_exec_algorithms_registers_distinct_class_derived_ids() -> None:
    """
    Test add exec algorithms registers distinct class derived ids.
    """
    engine = BacktestEngine(BacktestEngineConfig(bypass_logging=True, run_analysis=False))
    first = FirstDefaultExecutionAlgorithm()
    second = SecondDefaultExecutionAlgorithm()

    engine.add_exec_algorithms([first, second])

    assert first.exec_algorithm_id == ExecAlgorithmId("FirstDefaultExecutionAlgorithm")
    assert first.is_registered() is True
    assert second.exec_algorithm_id == ExecAlgorithmId("SecondDefaultExecutionAlgorithm")
    assert second.is_registered() is True
    engine.dispose()


def test_execution_algorithm_deny_order_updates_cache_once() -> None:
    """
    Test execution algorithm deny order updates cache once.
    """
    engine = BacktestEngine(BacktestEngineConfig(bypass_logging=True, run_analysis=False))

    exec_algorithm = ExecutionAlgorithm(
        ExecutionAlgorithmConfig(exec_algorithm_id=ExecAlgorithmId("PY-DENY")),
    )

    engine.add_exec_algorithm(exec_algorithm)
    order = create_market_order()
    reason = "VALIDATION_FAILED: invalid Python execution schedule"

    exec_algorithm.deny_order(order, reason)
    exec_algorithm.deny_order(order, reason)

    cached_order = exec_algorithm.cache.order(order.client_order_id)
    assert cached_order.status == OrderStatus.DENIED
    assert cached_order.event_count == 2
    assert isinstance(cached_order.last_event, OrderDenied)
    assert cached_order.last_event.reason == reason
    assert cached_order.last_event.strategy_id == order.strategy_id
    engine.dispose()


def test_twap_algorithm_requires_exec_algorithm_id() -> None:
    """
    Test the TWAP algorithm requires an explicit ID at construction.
    """
    with pytest.raises(ValueError, match="TwapAlgorithm config requires `exec_algorithm_id`"):
        TwapAlgorithm(ExecutionAlgorithmConfig())


@pytest.mark.parametrize("algorithm_type", [SplitAlgorithm, TwapAlgorithm])
def test_native_algorithm_rejects_wrong_config_type(algorithm_type: type) -> None:
    """
    Test native algorithms reject a config of another type.
    """
    with pytest.raises(TypeError, match="is not an instance of 'ExecutionAlgorithmConfig'"):
        algorithm_type(DataActorConfig())


@pytest.mark.parametrize("algorithm_type", [SplitAlgorithm, TwapAlgorithm])
def test_native_algorithm_retains_config(algorithm_type: type) -> None:
    """
    Test native algorithms expose the config they were constructed from.
    """
    config = ExecutionAlgorithmConfig(
        exec_algorithm_id=ExecAlgorithmId("NATIVE-CONFIG"),
        use_hyphens_in_client_order_ids=False,
        log_events=False,
        log_commands=False,
    )

    retained = algorithm_type(config).config

    assert retained.exec_algorithm_id == ExecAlgorithmId("NATIVE-CONFIG")
    assert retained.use_hyphens_in_client_order_ids is False
    assert retained.log_events is False
    assert retained.log_commands is False


@pytest.mark.parametrize("algorithm_type", [SplitAlgorithm, TwapAlgorithm])
def test_add_exec_algorithm_rejects_duplicate_native_id(algorithm_type: type) -> None:
    """
    Test a native algorithm refused for a duplicate ID stays usable on another engine.
    """
    engine = BacktestEngine(BacktestEngineConfig(bypass_logging=True, run_analysis=False))
    config = ExecutionAlgorithmConfig(exec_algorithm_id=ExecAlgorithmId("NATIVE-DUPLICATE"))
    registered = algorithm_type(config)
    refused = algorithm_type(config)
    engine.add_exec_algorithm(registered)

    with pytest.raises(RuntimeError, match="'NATIVE-DUPLICATE' is already registered"):
        engine.add_exec_algorithm(refused)

    with pytest.raises(RuntimeError, match="instance is already registered"):
        engine.add_exec_algorithm(registered)

    engine.dispose()
    other = BacktestEngine(BacktestEngineConfig(bypass_logging=True, run_analysis=False))
    other.add_exec_algorithm(refused)

    with pytest.raises(RuntimeError, match="'NATIVE-DUPLICATE' is already registered"):
        other.add_exec_algorithm(algorithm_type(config))

    other.dispose()


def test_split_algorithm_id_defaults_to_split() -> None:
    """
    Test the SPLIT algorithm registers under its default ID.
    """
    engine = BacktestEngine(BacktestEngineConfig(bypass_logging=True, run_analysis=False))
    engine.add_exec_algorithm(SplitAlgorithm(ExecutionAlgorithmConfig()))

    with pytest.raises(RuntimeError, match="'SPLIT' is already registered"):
        engine.add_exec_algorithm(SplitAlgorithm(ExecutionAlgorithmConfig()))

    engine.dispose()


def test_add_exec_algorithm_from_config_registers_importable_algorithm() -> None:
    """
    Test add exec algorithm from config registers importable algorithm.
    """
    RequiredConfigBacktestExecutionAlgorithm.received_exec_algorithm_id = None
    engine = BacktestEngine(BacktestEngineConfig(bypass_logging=True, run_analysis=False))

    config = ImportableExecutionAlgorithmConfig(
        exec_algorithm_path=(
            "tests.unit.backtest.test_backtest_engine_exec_algorithms:"
            "RequiredConfigBacktestExecutionAlgorithm"
        ),
        config_path=(
            "tests.unit.backtest.test_backtest_engine_exec_algorithms:"
            "RequiredConfigBacktestExecutionAlgorithmConfig"
        ),
        config={"exec_algorithm_id": "BACKTEST-ALGO-CONFIG"},
    )

    engine.add_exec_algorithm_from_config(config)

    assert (
        RequiredConfigBacktestExecutionAlgorithm.received_exec_algorithm_id
        == "BACKTEST-ALGO-CONFIG"
    )
    engine.dispose()


def test_add_exec_algorithm_from_config_rejects_invalid_path() -> None:
    """
    Test add exec algorithm from config rejects invalid path.
    """
    engine = BacktestEngine(BacktestEngineConfig(bypass_logging=True, run_analysis=False))

    config = ImportableExecutionAlgorithmConfig(
        exec_algorithm_path="invalid_path_no_colon",
        config_path="module:Config",
        config={},
    )

    with pytest.raises(ValueError, match="exec_algorithm_path must be in format"):
        engine.add_exec_algorithm_from_config(config)

    engine.dispose()


def test_add_exec_algorithm_from_config_rejects_nonexistent_module() -> None:
    """
    Test add exec algorithm from config rejects nonexistent module.
    """
    engine = BacktestEngine(BacktestEngineConfig(bypass_logging=True, run_analysis=False))

    config = ImportableExecutionAlgorithmConfig(
        exec_algorithm_path="nonexistent.module:SomeClass",
        config_path="nonexistent.module:SomeConfig",
        config={},
    )

    with pytest.raises(RuntimeError, match="Failed to import module"):
        engine.add_exec_algorithm_from_config(config)

    engine.dispose()


def test_add_exec_algorithm_from_config_rejects_duplicate_registration() -> None:
    """
    Test add exec algorithm from config rejects duplicate registration.
    """
    engine = BacktestEngine(BacktestEngineConfig(bypass_logging=True, run_analysis=False))

    config = ImportableExecutionAlgorithmConfig(
        exec_algorithm_path="tests.unit.common.actor:TestExecutionAlgorithm",
        config_path="tests.unit.common.actor:TestExecutionAlgorithmConfig",
        config={"actor_id": "BACKTEST-ALGO-DUPLICATE"},
    )

    engine.add_exec_algorithm_from_config(config)

    with pytest.raises(RuntimeError, match="'BACKTEST-ALGO-DUPLICATE' is already registered"):
        engine.add_exec_algorithm_from_config(config)

    engine.dispose()


def test_add_exec_algorithm_from_config_rejects_running_engine() -> None:
    """
    Test add exec algorithm from config rejects running engine.
    """
    RequiredConfigBacktestExecutionAlgorithm.received_exec_algorithm_id = None
    engine = BacktestEngine(BacktestEngineConfig(bypass_logging=True, run_analysis=False))

    config = ImportableExecutionAlgorithmConfig(
        exec_algorithm_path=(
            "tests.unit.backtest.test_backtest_engine_exec_algorithms:"
            "RequiredConfigBacktestExecutionAlgorithm"
        ),
        config_path=(
            "tests.unit.backtest.test_backtest_engine_exec_algorithms:"
            "RequiredConfigBacktestExecutionAlgorithmConfig"
        ),
        config={"exec_algorithm_id": "BACKTEST-ALGO-RUNNING"},
    )

    try:
        engine.run(streaming=True)
        with pytest.raises(RuntimeError, match="Cannot add execution algorithms to running trader"):
            engine.add_exec_algorithm_from_config(config)
        # Guard runs before constructing the user class, so the constructor never fires
        assert RequiredConfigBacktestExecutionAlgorithm.received_exec_algorithm_id is None
    finally:
        engine.dispose()


def test_add_exec_algorithm_from_config_registers_non_forwarding_subclass_under_config_id() -> None:
    """
    Register a non-forwarding subclass under the config id.
    """
    engine = BacktestEngine(BacktestEngineConfig(bypass_logging=True, run_analysis=False))

    config = ImportableExecutionAlgorithmConfig(
        exec_algorithm_path=(
            "tests.unit.backtest.test_backtest_engine_exec_algorithms:"
            "RequiredConfigBacktestExecutionAlgorithm"
        ),
        config_path=(
            "tests.unit.backtest.test_backtest_engine_exec_algorithms:"
            "RequiredConfigBacktestExecutionAlgorithmConfig"
        ),
        config={"exec_algorithm_id": "BACKTEST-ALGO-NOFORWARD"},
    )

    engine.add_exec_algorithm_from_config(config)

    # Subclass omits forwarding config to super().__init__(); __new__ still retains it, so
    # the dup add collides on the configured id rather than a default.
    with pytest.raises(RuntimeError, match="'BACKTEST-ALGO-NOFORWARD' is already registered"):
        engine.add_exec_algorithm_from_config(config)

    engine.dispose()


def test_add_exec_algorithm_registers_constructed_v2_instance() -> None:
    """
    Test add exec algorithm registers constructed v2 instance.
    """
    engine = BacktestEngine(BacktestEngineConfig(bypass_logging=True, run_analysis=False))
    exec_algorithm_id = ExecAlgorithmId("BACKTEST-V2-INSTANCE")

    exec_algorithm = ExecutionAlgorithm(
        ExecutionAlgorithmConfig(exec_algorithm_id=exec_algorithm_id),
    )

    engine.add_exec_algorithm(exec_algorithm)

    assert exec_algorithm.exec_algorithm_id == exec_algorithm_id
    assert exec_algorithm.is_registered() is True
    assert exec_algorithm.is_ready() is True
    assert exec_algorithm.portfolio.is_initialized() is False
    engine.dispose()


def test_add_exec_algorithm_registers_non_forwarding_instance_under_config_id() -> None:
    """
    Test add exec algorithm registers non forwarding instance under config id.
    """
    engine = BacktestEngine(BacktestEngineConfig(bypass_logging=True, run_analysis=False))
    engine.add_exec_algorithm(
        RequiredConfigBacktestExecutionAlgorithm(
            RequiredConfigBacktestExecutionAlgorithmConfig(
                exec_algorithm_id="BACKTEST-ALGO-INSTANCE",
            ),
        ),
    )

    # Subclass omits forwarding config to super().__init__(); __new__ retains it, so the
    # instance registers under the configured id.
    with pytest.raises(RuntimeError, match="'BACKTEST-ALGO-INSTANCE' is already registered"):
        engine.add_exec_algorithm(
            RequiredConfigBacktestExecutionAlgorithm(
                RequiredConfigBacktestExecutionAlgorithmConfig(
                    exec_algorithm_id="BACKTEST-ALGO-INSTANCE",
                ),
            ),
        )

    engine.dispose()


def test_add_exec_algorithm_from_config_rejects_disposed_engine() -> None:
    """
    Test add exec algorithm from config rejects disposed engine.
    """
    engine = BacktestEngine(BacktestEngineConfig(bypass_logging=True, run_analysis=False))

    config = ImportableExecutionAlgorithmConfig(
        exec_algorithm_path=(
            "tests.unit.backtest.test_backtest_engine_exec_algorithms:"
            "RequiredConfigBacktestExecutionAlgorithm"
        ),
        config_path=(
            "tests.unit.backtest.test_backtest_engine_exec_algorithms:"
            "RequiredConfigBacktestExecutionAlgorithmConfig"
        ),
        config={"exec_algorithm_id": "BACKTEST-ALGO-DISPOSED"},
    )

    engine.run()
    engine.dispose()

    with pytest.raises(RuntimeError, match="Cannot add components to disposed trader"):
        engine.add_exec_algorithm_from_config(config)


def test_add_exec_algorithms_from_configs_registers_multiple_algorithms() -> None:
    """
    Test add exec algorithms from configs registers multiple algorithms.
    """
    engine = BacktestEngine(BacktestEngineConfig(bypass_logging=True, run_analysis=False))

    configs = [
        ImportableExecutionAlgorithmConfig(
            exec_algorithm_path="tests.unit.common.actor:TestExecutionAlgorithm",
            config_path="tests.unit.common.actor:TestExecutionAlgorithmConfig",
            config={"actor_id": "BACKTEST-ALGO-A"},
        ),
        ImportableExecutionAlgorithmConfig(
            exec_algorithm_path="tests.unit.common.actor:TestExecutionAlgorithm",
            config_path="tests.unit.common.actor:TestExecutionAlgorithmConfig",
            config={"actor_id": "BACKTEST-ALGO-B"},
        ),
    ]

    engine.add_exec_algorithms_from_configs(configs)

    with pytest.raises(RuntimeError, match="'BACKTEST-ALGO-A' is already registered"):
        engine.add_exec_algorithm_from_config(configs[0])
    with pytest.raises(RuntimeError, match="'BACKTEST-ALGO-B' is already registered"):
        engine.add_exec_algorithm_from_config(configs[1])
    engine.dispose()


@pytest.mark.parametrize(
    ("method_name", "quantity", "kwargs", "error_message"),
    [
        (
            "spawn_market",
            "10",
            {"time_in_force": TimeInForce.GTD},
            "GTD not supported for Market orders",
        ),
        ("spawn_market", "0", {}, "invalid `Quantity` for 'quantity' not positive, was 0"),
        (
            "spawn_limit",
            "0",
            {"price": Price.from_str("1.25")},
            "invalid `Quantity` for 'quantity' not positive, was 0",
        ),
        (
            "spawn_limit",
            "10",
            {"price": Price.from_str("1.25"), "time_in_force": TimeInForce.GTD},
            "`expire_time` is required for `GTD` order",
        ),
        (
            "spawn_limit",
            "10",
            {"price": Price.from_str("1.25"), "display_qty": Quantity.from_str("11")},
            "`display_qty` may not exceed `quantity`",
        ),
        ("spawn_market_to_limit", "0", {}, "invalid `Quantity` for 'quantity' not positive, was 0"),
        (
            "spawn_market_to_limit",
            "10",
            {"time_in_force": TimeInForce.GTD},
            "`expire_time` is required for `GTD` order",
        ),
        (
            "spawn_market_to_limit",
            "10",
            {"display_qty": Quantity.from_str("11")},
            "`display_qty` may not exceed `quantity`",
        ),
    ],
)
def test_execution_algorithm_spawn_constructor_errors_raise_value_error(
    method_name: str,
    quantity: str,
    kwargs: dict,
    error_message: str,
) -> None:
    """
    Test invalid spawn parameters raise ValueError through the Python binding.
    """
    engine = BacktestEngine(BacktestEngineConfig(bypass_logging=True, run_analysis=False))

    algo = ExecutionAlgorithm(
        ExecutionAlgorithmConfig(exec_algorithm_id=ExecAlgorithmId("PY-SPAWN")),
    )

    engine.add_exec_algorithm(algo)
    primary = create_market_order()

    try:
        with pytest.raises(ValueError, match=re.escape(error_message)) as exc_info:
            getattr(algo, method_name)(
                primary,
                Quantity.from_str(quantity),
                reduce_primary=False,
                **kwargs,
            )

        assert str(exc_info.value) == error_message
        assert primary.quantity == Quantity.from_int(100_000)
    finally:
        engine.dispose()


def create_market_order(client_order_id: str = "O-PY-DENY") -> MarketOrder:
    """
    Create market order.
    """
    return MarketOrder(
        trader_id=TraderId("TRADER-001"),
        strategy_id=StrategyId("DENY-001"),
        instrument_id=InstrumentId.from_str("AUD/USD.SIM"),
        client_order_id=ClientOrderId(client_order_id),
        order_side=OrderSide.BUY,
        quantity=Quantity.from_int(100_000),
        init_id=UUID4(),
        ts_init=0,
        time_in_force=TimeInForce.GTC,
        reduce_only=False,
        quote_quantity=False,
    )
