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
Test bybit factories behavior.
"""

import re

import pytest
from unit.adapters.example_modules import capture_actor_example_main
from unit.adapters.example_modules import capture_data_tester_main
from unit.adapters.example_modules import capture_exec_tester_main
from unit.adapters.example_modules import load_example_module

from nautilus_trader.adapters.bybit import BybitDataClientConfig
from nautilus_trader.adapters.bybit import BybitDataClientFactory
from nautilus_trader.adapters.bybit import BybitEnvironment
from nautilus_trader.adapters.bybit import BybitExecutionClientConfig
from nautilus_trader.adapters.bybit import BybitExecutionClientFactory
from nautilus_trader.adapters.bybit import BybitProductType
from nautilus_trader.common import Environment
from nautilus_trader.config import ImportableActorConfig
from nautilus_trader.live import LiveNode
from nautilus_trader.live import LiveRiskEngineConfig
from nautilus_trader.model import AccountId
from nautilus_trader.model import TraderId


BYBIT = "BYBIT"
SMOKE_API_KEY = "test_key"
SMOKE_API_SECRET = "test_secret"
bybit_data_tester = load_example_module("bybit", "data_tester")
bybit_exec_tester = load_example_module("bybit", "exec_tester")
bybit_option_chain = load_example_module("bybit", "bybit_option_chain")


def test_bybit_factories_expose_python_names() -> None:
    """
    Test bybit factories expose python names.
    """
    assert BybitDataClientFactory().name() == BYBIT
    assert BybitExecutionClientFactory().name() == BYBIT


def test_data_config_rejects_public_endpoint_for_multiple_products() -> None:
    """
    Reject one official public stream for multiple configured products.
    """
    with pytest.raises(
        ValueError,
        match=r"^invalid base_url_ws_public: .*single configured product type$",
    ):
        BybitDataClientConfig(
            product_types=[BybitProductType.SPOT, BybitProductType.LINEAR],
            base_url_ws_public="wss://stream.bybit.com/v5/public/spot",
        )


def test_execution_config_rejects_endpoint_for_another_environment() -> None:
    """
    Reject an official private stream for a different environment.
    """
    with pytest.raises(
        ValueError,
        match=r"^invalid base_url_ws_private: Bybit Testnet endpoint conflicts with Mainnet$",
    ):
        BybitExecutionClientConfig(
            environment=BybitEnvironment.MAINNET,
            base_url_ws_private="wss://stream-testnet.bybit.com/v5/private",
        )


@pytest.mark.parametrize(
    ("kwargs", "message"),
    [
        ({"http_timeout_secs": 0}, "invalid http_timeout_secs: must be positive"),
        (
            {"retry_delay_initial_ms": 0},
            "invalid retry_delay_initial_ms: must be positive",
        ),
        (
            {"retry_delay_max_ms": 999},
            "invalid retry_delay_max_ms: must be >= retry_delay_initial_ms",
        ),
        (
            {"heartbeat_interval_secs": 0},
            "invalid heartbeat_interval_secs: must be positive",
        ),
        ({"proxy_url": ""}, "proxy_url must not be empty"),
        ({"base_url_http": " "}, "base_url_http must not be empty"),
    ],
)
@pytest.mark.parametrize("config_type", [BybitDataClientConfig, BybitExecutionClientConfig])
def test_configs_reject_invalid_transport_settings(
    config_type: type,
    kwargs: dict,
    message: str,
) -> None:
    """
    Reject transport settings that cannot work, naming the field.
    """
    with pytest.raises(ValueError, match=f"^{re.escape(message)}$"):
        config_type(**kwargs)


@pytest.mark.parametrize(
    ("kwargs", "message"),
    [
        ({"auth_timeout_secs": 0}, "invalid auth_timeout_secs: must be positive"),
        ({"recv_window_ms": 0}, "invalid recv_window_ms: must be positive"),
        ({"base_url_ws_private": ""}, "base_url_ws_private must not be empty"),
        ({"base_url_ws_trade": ""}, "base_url_ws_trade must not be empty"),
        ({"api_key": ""}, "api_key must not be empty"),
        ({"api_secret": " "}, "api_secret must not be empty"),
    ],
)
def test_execution_config_rejects_invalid_execution_settings(kwargs: dict, message: str) -> None:
    """
    Reject execution settings that cannot work, naming the field.
    """
    with pytest.raises(ValueError, match=f"^{re.escape(message)}$"):
        BybitExecutionClientConfig(**kwargs)


def test_data_config_accepts_disabled_and_unused_settings() -> None:
    """
    Accept zeros that disable a data feature and values the data client ignores.
    """
    config = BybitDataClientConfig(
        api_key="",
        api_secret="",
        base_url_ws_private="",
        recv_window_ms=0,
        update_instruments_interval_mins=0,
        instrument_status_poll_secs=0,
        book_snapshot_timeout_secs=0,
    )

    assert config.update_instruments_interval_mins == 0
    assert config.instrument_status_poll_secs == 0
    assert config.book_snapshot_timeout_secs == 0


def test_execution_client_uses_explicit_credentials_before_environment(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """
    Reject blank environment credentials unless explicit values replace them.
    """
    monkeypatch.setenv("BYBIT_API_KEY", " ")
    monkeypatch.setenv("BYBIT_API_SECRET", SMOKE_API_SECRET)

    def add_client(config: BybitExecutionClientConfig) -> None:
        LiveNode.builder(
            "BYBIT-CREDENTIALS-PYTEST-001",
            TraderId.from_str("TESTER-001"),
            Environment.LIVE,
        ).add_exec_client(None, BybitExecutionClientFactory(), config).build()

    with pytest.raises(Exception, match=r"BYBIT_API_KEY must not be empty"):
        add_client(BybitExecutionClientConfig())

    add_client(BybitExecutionClientConfig(api_key=SMOKE_API_KEY, api_secret=SMOKE_API_SECRET))


def test_live_node_builder_accepts_bybit_data_factory() -> None:
    """
    Test live node builder accepts bybit data factory.
    """
    trader_id = TraderId.from_str("TESTER-001")

    node = (
        LiveNode.builder("BYBIT-DATA-PYTEST-001", trader_id, Environment.LIVE)
        .add_data_client(
            None,
            BybitDataClientFactory(),
            BybitDataClientConfig(
                product_types=[BybitProductType.LINEAR],
                environment=BybitEnvironment.MAINNET,
            ),
        )
        .build()
    )

    assert node.trader_id == trader_id
    assert node.environment == Environment.LIVE


def test_live_node_builder_accepts_bybit_exec_factory() -> None:
    """
    Test live node builder accepts bybit exec factory.
    """
    trader_id = TraderId.from_str("TESTER-001")
    account_id = AccountId.from_str("BYBIT-001")

    node = (
        LiveNode.builder("BYBIT-EXEC-PYTEST-001", trader_id, Environment.LIVE)
        .with_risk_engine_config(LiveRiskEngineConfig(bypass=True))
        .add_data_client(
            None,
            BybitDataClientFactory(),
            BybitDataClientConfig(
                product_types=[BybitProductType.LINEAR],
                environment=BybitEnvironment.MAINNET,
            ),
        )
        .add_exec_client(
            None,
            BybitExecutionClientFactory(),
            BybitExecutionClientConfig(
                product_types=[BybitProductType.LINEAR],
                environment=BybitEnvironment.MAINNET,
                api_key=SMOKE_API_KEY,
                api_secret=SMOKE_API_SECRET,
                account_id=account_id,
            ),
        )
        .build()
    )

    assert node.trader_id == trader_id
    assert node.environment == Environment.LIVE


def test_bybit_data_tester_runs(monkeypatch: pytest.MonkeyPatch) -> None:
    """
    Test bybit data tester runs.
    """
    captured = capture_data_tester_main(monkeypatch, bybit_data_tester)
    kwargs = captured["data_tester_kwargs"]

    assert isinstance(kwargs, dict)
    assert kwargs["subscribe_funding_rates"] is True
    assert captured["run_called"] is True


def test_bybit_exec_tester_runs_live_orders(monkeypatch: pytest.MonkeyPatch) -> None:
    """
    Test bybit exec tester runs live orders.
    """
    captured = capture_exec_tester_main(monkeypatch, bybit_exec_tester)
    kwargs = captured["exec_tester_kwargs"]

    assert isinstance(kwargs, dict)
    assert kwargs["dry_run"] is False
    assert kwargs["enable_limit_buys"] is True
    assert kwargs["enable_limit_sells"] is True
    assert captured["run_called"] is True


def test_bybit_option_chain_runs(monkeypatch: pytest.MonkeyPatch) -> None:
    """
    Test bybit option chain runs.
    """
    captured = capture_actor_example_main(monkeypatch, bybit_option_chain)
    data_client_args = captured["data_client_args"]
    actor_config = captured["importable_actor_config"]

    assert isinstance(data_client_args, tuple)
    assert data_client_args[0] is None
    assert isinstance(data_client_args[1], BybitDataClientFactory)
    assert isinstance(data_client_args[2], BybitDataClientConfig)
    assert data_client_args[2].product_types == [BybitProductType.OPTION]
    assert data_client_args[2].environment == BybitEnvironment.MAINNET

    assert isinstance(actor_config, ImportableActorConfig)
    assert actor_config.actor_path == "bybit_option_chain:OptionChainTester"
    assert actor_config.config_path == "bybit_option_chain:OptionChainTesterConfig"
    assert actor_config.config == {
        "actor_id": "BYBIT-OPTION-CHAIN-001",
        "underlying": "BTC",
        "strikes_above": 3,
        "strikes_below": 3,
        "snapshot_interval_ms": 5_000,
    }
    assert captured["run_called"] is True
