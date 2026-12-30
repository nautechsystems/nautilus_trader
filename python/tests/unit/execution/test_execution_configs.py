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
Test execution configs behavior.
"""

import pytest

from nautilus_trader.execution import ExecutionEngineConfig
from nautilus_trader.execution import OrderEmulatorConfig
from nautilus_trader.model import ClientId


def test_execution_engine_config_defaults() -> None:
    """
    Test execution engine config defaults.
    """
    config = ExecutionEngineConfig()
    assert config.load_cache is True
    assert config.manage_own_order_books is False
    assert config.snapshot_orders is False
    assert config.snapshot_positions is False
    assert config.snapshot_positions_interval_secs is None
    assert config.allow_overfills is False
    assert config.filter_unclaimed_external_orders is False
    assert config.purge_from_database is False
    assert config.debug is False


def test_execution_engine_config_with_overrides() -> None:
    """
    Test execution engine config with overrides.
    """
    client_id = ClientId("EXEC-001")

    config = ExecutionEngineConfig(
        load_cache=False,
        manage_own_order_books=True,
        snapshot_orders=True,
        snapshot_positions=True,
        snapshot_positions_interval_secs=5.0,
        allow_overfills=True,
        filter_unclaimed_external_orders=True,
        external_clients=[client_id],
        purge_closed_orders_interval_mins=1,
        purge_closed_orders_buffer_mins=2,
        purge_closed_positions_interval_mins=3,
        purge_closed_positions_buffer_mins=4,
        purge_account_events_interval_mins=5,
        purge_account_events_lookback_mins=6,
        purge_from_database=True,
        debug=True,
    )

    assert config.load_cache is False
    assert config.manage_own_order_books is True
    assert config.snapshot_orders is True
    assert config.snapshot_positions is True
    assert config.snapshot_positions_interval_secs == 5.0
    assert config.allow_overfills is True
    assert config.filter_unclaimed_external_orders is True
    assert config.external_clients == [client_id]
    assert config.purge_closed_orders_interval_mins == 1
    assert config.purge_closed_orders_buffer_mins == 2
    assert config.purge_closed_positions_interval_mins == 3
    assert config.purge_closed_positions_buffer_mins == 4
    assert config.purge_account_events_interval_mins == 5
    assert config.purge_account_events_lookback_mins == 6
    assert config.purge_from_database is True
    assert config.debug is True


@pytest.mark.parametrize(
    "kwargs",
    [
        {"snapshot_positions_interval_secs": 0.0},
        {"snapshot_positions_interval_secs": -1.0},
        {"purge_closed_orders_interval_mins": 0},
        {"purge_closed_positions_interval_mins": 0},
        {"purge_account_events_interval_mins": 0},
    ],
)
def test_execution_engine_config_rejects_non_positive_intervals(kwargs: object) -> None:
    """
    Test execution engine config rejects non positive intervals.
    """
    with pytest.raises(ValueError, match="must be a positive"):
        ExecutionEngineConfig(**kwargs)


def test_execution_engine_config_repr() -> None:
    """
    Test execution engine config repr.
    """
    config = ExecutionEngineConfig()
    assert "ExecutionEngineConfig" in repr(config)


def test_order_emulator_config_defaults() -> None:
    """
    Test order emulator config defaults.
    """
    config = OrderEmulatorConfig()
    assert config.debug is False


def test_order_emulator_config_debug_enabled() -> None:
    """
    Test order emulator config debug enabled.
    """
    config = OrderEmulatorConfig(debug=True)
    assert config.debug is True


def test_order_emulator_config_repr() -> None:
    """
    Test order emulator config repr.
    """
    config = OrderEmulatorConfig()
    assert "OrderEmulatorConfig" in repr(config)
