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
Test configs behavior.
"""

from pathlib import Path

import pytest

from nautilus_trader.common import DataActorConfig
from nautilus_trader.common import FileWriterConfig
from nautilus_trader.common import ImportableActorConfig
from nautilus_trader.common import LoggerConfig
from nautilus_trader.common import LogLevel
from nautilus_trader.common import MessageBusConfig
from nautilus_trader.config import CacheConfig
from nautilus_trader.model import ActorId
from nautilus_trader.model import NautilusDataType


def test_cache_config_defaults() -> None:
    """
    Test cache config defaults.
    """
    config = CacheConfig(
        None,
        False,
        None,
        None,
        True,
        False,
        False,
        True,
        10000,
        10000,
        True,
        True,
    )

    assert str(config.encoding) == "SerializationEncoding.JSON"
    assert config.timestamps_as_iso8601 is False
    assert config.buffer_interval_ms is None
    assert config.bulk_read_batch_size is None
    assert config.use_trader_prefix is True
    assert config.use_instance_id is False
    assert config.flush_on_start is False
    assert config.drop_instruments_on_reset is True
    assert config.data_capacity == 10000
    assert config.bar_capacity == 10000
    assert config.save_market_data is True
    assert config.persist_account_events is True
    assert config.market_data_types is None


def test_cache_config_accepts_explicit_values() -> None:
    """
    Test cache config accepts explicit values.
    """
    # Get SerializationEncoding.JSON via the enum type
    default = CacheConfig(
        None,
        False,
        None,
        None,
        True,
        False,
        False,
        True,
        10000,
        10000,
        True,
        True,
    )

    json_encoding = type(default.encoding).JSON

    config = CacheConfig(
        json_encoding,
        True,
        100,
        500,
        False,
        True,
        True,
        False,
        5000,
        2000,
        False,
        False,
    )

    assert config.encoding == json_encoding
    assert config.timestamps_as_iso8601 is True
    assert config.buffer_interval_ms == 100
    assert config.bulk_read_batch_size == 500
    assert config.use_trader_prefix is False
    assert config.use_instance_id is True
    assert config.flush_on_start is True
    assert config.drop_instruments_on_reset is False
    assert config.data_capacity == 5000
    assert config.bar_capacity == 2000
    assert config.save_market_data is False
    assert config.persist_account_events is False


def test_cache_config_rejects_public_string_encoding_argument() -> None:
    """
    Test cache config rejects public string encoding argument.
    """
    with pytest.raises(TypeError, match="SerializationEncoding"):
        CacheConfig("msgpack", False, True, True, False, False, False, 1000, 1000, 100, 1000, True)


def test_cache_config_rejects_embedded_database_config() -> None:
    """
    Test cache config rejects embedded database config.
    """
    with pytest.raises(TypeError, match="database"):
        CacheConfig(database=None)


@pytest.mark.parametrize(
    "market_data_types",
    [[NautilusDataType.Bar, NautilusDataType.Custom("GreeksData")], []],
)
def test_cache_config_accepts_market_data_types(
    market_data_types: list[NautilusDataType],
) -> None:
    """
    Test that the cache config exposes the selected market data kinds.
    """
    config = CacheConfig(save_market_data=True, market_data_types=market_data_types)

    assert config.save_market_data is True
    assert config.market_data_types == market_data_types


def test_cache_config_rejects_positional_market_data_types() -> None:
    """
    Test that the market data type selection requires a keyword argument.
    """
    with pytest.raises(TypeError, match="positional arguments"):
        CacheConfig(*([None] * 12), [NautilusDataType.Bar])


def test_cache_config_rejects_string_market_data_types_item() -> None:
    """
    Test that the market data type selection requires typed entries.
    """
    with pytest.raises(TypeError, match="NautilusDataType"):
        CacheConfig(market_data_types=["Bar"])


def test_data_actor_config_accepts_explicit_kwargs() -> None:
    """
    Test data actor config accepts explicit kwargs.
    """
    config = DataActorConfig(
        actor_id=ActorId("ACTOR-001"),
        log_events=False,
        log_commands=True,
    )

    assert isinstance(config, DataActorConfig)
    assert config.actor_id == ActorId("ACTOR-001")
    assert config.log_events is False
    assert config.log_commands is True


def test_data_actor_config_defaults_are_readable() -> None:
    """
    Test data actor config defaults are readable.
    """
    config = DataActorConfig()

    assert config.actor_id is None
    assert config.log_events is True
    assert config.log_commands is True


def test_data_actor_config_fields_are_writable_from_python_subclasses() -> None:
    """
    Test data actor config fields are writable from python subclasses.
    """

    class PythonDataActorConfig(DataActorConfig):
        """
        Collect python data actor config tests.
        """

        def __init__(self) -> None:
            """
            Initialize the instance.
            """
            self.actor_id = ActorId("ACTOR-002")
            self.log_events = False
            self.log_commands = False

    config = PythonDataActorConfig()

    assert config.actor_id == ActorId("ACTOR-002")
    assert config.log_events is False
    assert config.log_commands is False


def test_file_writer_config_construction(tmp_path: Path) -> None:
    """
    Test file writer config construction.
    """
    config = FileWriterConfig(
        directory=str(tmp_path),
        file_name="common.log",
        file_format="json",
        file_rotate=(1, 2),
    )

    assert config.directory == str(tmp_path)
    assert config.file_name == "common.log"
    assert config.file_format == "json"
    assert config.file_rotate == (1, 2)


def test_importable_actor_config_fields() -> None:
    """
    Test importable actor config fields.
    """
    config = ImportableActorConfig(
        actor_path="tests.unit.common.actor:TestActor",
        config_path="tests.unit.common.actor:TestActorConfig",
        config={"log_events": False},
    )

    assert config.actor_path == "tests.unit.common.actor:TestActor"
    assert config.config_path == "tests.unit.common.actor:TestActorConfig"
    assert config.config == {"log_events": False}


def test_logger_config_from_spec() -> None:
    """
    Test logger config from spec.
    """
    config = LoggerConfig.from_spec("stdout=INFO;file=DEBUG")

    assert type(config).__name__ == "LoggerConfig"


def test_logger_config_readback(tmp_path: Path) -> None:
    """
    Test logger config readback.
    """
    file_config = FileWriterConfig(directory=str(tmp_path), file_name="events.log")

    config = LoggerConfig(
        stdout_level=LogLevel.DEBUG,
        fileout_level=LogLevel.ERROR,
        component_levels={"RiskEngine": "WARNING"},
        is_colored=False,
        print_config=True,
        bypass_logging=True,
        log_components_only=True,
        file_config=file_config,
        clear_log_file=True,
        fileout_sync_on_flush=False,
        buffered_stdout=True,
        module_levels={"nautilus_backtest::engine": "DEBUG"},
        use_tracing=True,
    )

    assert config.stdout_level == LogLevel.DEBUG
    assert config.fileout_level == LogLevel.ERROR
    assert config.component_levels == {"RiskEngine": "WARN"}
    assert config.module_levels == {"nautilus_backtest::engine": "DEBUG"}
    assert config.use_tracing is True
    assert config.is_colored is False
    assert config.print_config is True
    assert config.bypass_logging is True
    assert config.log_components_only is True
    assert config.file_config is not None
    assert config.file_config.file_name == "events.log"
    assert config.clear_log_file is True
    assert config.fileout_sync_on_flush is False
    assert config.buffered_stdout is True


def test_message_bus_config_defaults() -> None:
    """
    Test message bus config defaults.
    """
    config = MessageBusConfig()

    assert config.timestamps_as_iso8601 is False
    assert config.buffer_interval_ms is None
    assert config.autotrim_mins is None
    assert config.autotrim_maxlen is None
    assert config.use_trader_prefix is True
    assert config.use_trader_id is True
    assert config.use_instance_id is False
    assert config.stream_per_topic is True
    assert config.streams_prefix == "stream"
    assert config.external_streams is None
    assert config.types_filter is None
    assert config.heartbeat_interval_secs is None


def test_message_bus_config_accepts_explicit_kwargs() -> None:
    """
    Test message bus config accepts explicit kwargs.
    """
    config = MessageBusConfig(
        timestamps_as_iso8601=True,
        buffer_interval_ms=7,
        autotrim_mins=8,
        autotrim_maxlen=1_000,
        use_trader_prefix=False,
        use_trader_id=False,
        use_instance_id=True,
        streams_prefix="streams",
        stream_per_topic=False,
        external_streams=["orders", "fills"],
        types_filter=["Signal", "CustomData"],
        heartbeat_interval_secs=9,
    )

    assert config.timestamps_as_iso8601 is True
    assert config.buffer_interval_ms == 7
    assert config.autotrim_mins == 8
    assert config.autotrim_maxlen == 1_000
    assert config.use_trader_prefix is False
    assert config.use_trader_id is False
    assert config.use_instance_id is True
    assert config.streams_prefix == "streams"
    assert config.stream_per_topic is False
    assert config.external_streams == ["orders", "fills"]
    assert config.types_filter == ["Signal", "CustomData"]
    assert config.heartbeat_interval_secs == 9


def test_message_bus_config_rejects_embedded_backing_config() -> None:
    """
    Test message bus config rejects embedded backing config.
    """
    with pytest.raises(TypeError, match="backing"):
        MessageBusConfig(backing=None)


def test_cache_config_uses_data_capacity_keyword() -> None:
    """
    Expose the renamed capacity and reject the old keyword.
    """
    config = CacheConfig(data_capacity=7, bar_capacity=3)

    assert config.data_capacity == 7
    assert config.bar_capacity == 3
    with pytest.raises(TypeError, match="tick_capacity"):
        CacheConfig(tick_capacity=7)
