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
Test risk configs behavior.
"""

from decimal import Decimal

import pytest

from nautilus_trader.model import TradingState
from nautilus_trader.model import Venue
from nautilus_trader.risk import RiskEngineConfig


def test_risk_engine_config_defaults() -> None:
    """
    Test risk engine config defaults.
    """
    config = RiskEngineConfig()

    assert config.bypass is False
    assert config.debug is False
    assert config.max_order_submit_rate == "100/00:00:01"
    assert config.max_order_modify_rate == "100/00:00:01"
    assert config.max_notional_per_order == {}
    assert config.full_position_exit_venues == []
    assert config.initial_trading_state == TradingState.ACTIVE


def test_risk_engine_config_explicit() -> None:
    """
    Test risk engine config explicit.
    """
    config = RiskEngineConfig(
        bypass=True,
        max_order_submit_rate="250/00:00:05",
        max_order_modify_rate="50/00:01:00",
        max_notional_per_order={"ETHUSDT.BINANCE": "100000.50"},
        full_position_exit_venues=[Venue("BINANCE")],
        debug=True,
    )

    assert config.bypass is True
    assert config.debug is True
    assert config.max_order_submit_rate == "250/00:00:05"
    assert config.max_order_modify_rate == "50/00:01:00"
    assert config.max_notional_per_order == {"ETHUSDT.BINANCE": "100000.50"}
    assert config.full_position_exit_venues == [Venue("BINANCE")]


def test_risk_engine_config_round_trips_hours_component() -> None:
    """
    Test risk engine config round trips hours component.
    """
    config = RiskEngineConfig(
        max_order_submit_rate="5/01:30:45",
        max_order_modify_rate="10/02:00:00",
    )

    assert config.max_order_submit_rate == "5/01:30:45"
    assert config.max_order_modify_rate == "10/02:00:00"


def test_risk_engine_config_accepts_int_notional_values() -> None:
    """
    Test risk engine config accepts int notional values.
    """
    config = RiskEngineConfig(max_notional_per_order={"ETHUSDT.BINANCE": 100_000})

    assert config.max_notional_per_order == {"ETHUSDT.BINANCE": "100000"}


def test_risk_engine_config_accepts_decimal_notional_values() -> None:
    """
    Test risk engine config accepts decimal notional values.
    """
    config = RiskEngineConfig(max_notional_per_order={"ETHUSDT.BINANCE": Decimal("2500.75")})

    assert config.max_notional_per_order == {"ETHUSDT.BINANCE": "2500.75"}


@pytest.mark.parametrize(
    "value",
    [
        "bad-rate",  # no slash
        "100/00:00",  # missing segment
        "100/aa:00:01",  # non-numeric interval component
        "abc/00:00:01",  # non-numeric limit
        "100/00:00:01:00",  # trailing segment
    ],
)
def test_risk_engine_config_rejects_malformed_rate_limit(value: object) -> None:
    """
    Test risk engine config rejects malformed rate limit.
    """
    with pytest.raises(ValueError, match="max_order_submit_rate"):
        RiskEngineConfig(max_order_submit_rate=value)


def test_risk_engine_config_rejects_malformed_modify_rate() -> None:
    """
    Test risk engine config rejects malformed modify rate.
    """
    with pytest.raises(ValueError, match="max_order_modify_rate"):
        RiskEngineConfig(max_order_modify_rate="bad-rate")


def test_risk_engine_config_rejects_zero_rate_limit_values() -> None:
    """
    Test risk engine config rejects zero rate limit values.
    """
    with pytest.raises(ValueError, match="Invalid limit"):
        RiskEngineConfig(max_order_submit_rate="0/00:00:01")

    with pytest.raises(ValueError, match="Invalid interval_ns"):
        RiskEngineConfig(max_order_modify_rate="100/00:00:00")


def test_risk_engine_config_rejects_invalid_instrument_id() -> None:
    """
    Test risk engine config rejects invalid instrument id.
    """
    with pytest.raises(ValueError, match="max_notional_per_order"):
        RiskEngineConfig(max_notional_per_order={"INVALID": "1000"})


def test_risk_engine_config_rejects_invalid_notional() -> None:
    """
    Test risk engine config rejects invalid notional.
    """
    with pytest.raises(ValueError, match="max_notional_per_order"):
        RiskEngineConfig(max_notional_per_order={"ETHUSDT.BINANCE": "not-a-number"})


@pytest.mark.parametrize("value", ["0", "-1"])
def test_risk_engine_config_rejects_non_positive_notional(value: object) -> None:
    """
    Test risk engine config rejects non positive notional.
    """
    with pytest.raises(ValueError, match="max_notional_per_order"):
        RiskEngineConfig(max_notional_per_order={"ETHUSDT.BINANCE": value})


def test_risk_engine_config_rejects_unsupported_args() -> None:
    """
    Test risk engine config rejects unsupported args.
    """
    with pytest.raises(TypeError, match="qsize"):
        RiskEngineConfig(qsize=25_000)


def test_risk_engine_config_repr() -> None:
    """
    Test risk engine config repr.
    """
    config = RiskEngineConfig(bypass=True, debug=True)

    repr_str = repr(config)

    assert "RiskEngineConfig" in repr_str
    assert "bypass: true" in repr_str
    assert "debug: true" in repr_str


@pytest.mark.parametrize("state", [TradingState.ACTIVE, TradingState.REDUCING, TradingState.HALTED])
def test_risk_engine_config_initial_trading_state(state: TradingState) -> None:
    """
    Test risk engine config accepts explicit initial trading states.
    """
    config = RiskEngineConfig(initial_trading_state=state)

    assert config.initial_trading_state == state


@pytest.mark.parametrize("state", [TradingState.REDUCING, TradingState.HALTED])
def test_risk_engine_config_rejects_bypass_with_non_active_initial_trading_state(
    state: TradingState,
) -> None:
    """
    Test risk engine config rejects bypass paired with a non-ACTIVE initial state.
    """
    with pytest.raises(ValueError, match="initial_trading_state"):
        RiskEngineConfig(bypass=True, initial_trading_state=state)
