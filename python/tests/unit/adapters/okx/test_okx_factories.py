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
Test okx factories behavior.
"""

from typing import Any

import pytest
from unit.adapters.example_modules import load_example_module

from nautilus_trader.adapters.okx import OKX
from nautilus_trader.adapters.okx import OKXDataClientConfig
from nautilus_trader.adapters.okx import OKXDataClientFactory
from nautilus_trader.adapters.okx import OKXEnvironment
from nautilus_trader.adapters.okx import OKXExecutionClientConfig
from nautilus_trader.adapters.okx import OKXExecutionClientFactory
from nautilus_trader.adapters.okx import OKXInstrumentType
from nautilus_trader.common import Environment
from nautilus_trader.live import LiveNode
from nautilus_trader.live import LiveRiskEngineConfig
from nautilus_trader.model import AccountId
from nautilus_trader.model import TraderId
from nautilus_trader.testkit import ExecTester
from nautilus_trader.testkit import ExecTesterConfig


SMOKE_API_KEY = "test_key"
SMOKE_API_SECRET = "test_secret"
SMOKE_API_PASSPHRASE = "test_passphrase"
okx_exec_tester = load_example_module("okx", "exec_tester")


def test_okx_factories_expose_python_names() -> None:
    """
    Test okx factories expose python names.
    """
    data_factory = OKXDataClientFactory()
    exec_factory = OKXExecutionClientFactory()

    assert data_factory.name() == OKX
    assert exec_factory.name() == OKX


def test_okx_data_config_preserves_positional_environment() -> None:
    """
    Test okx data config preserves positional environment.
    """
    config = OKXDataClientConfig(None, OKXEnvironment.DEMO)

    assert config.environment == OKXEnvironment.DEMO


@pytest.mark.parametrize(
    "instrument_types",
    [
        pytest.param([OKXInstrumentType.ANY], id="any"),
        pytest.param([OKXInstrumentType.SWAP, OKXInstrumentType.ANY], id="mixed"),
    ],
)
def test_okx_configs_reject_any_instrument_type(
    instrument_types: list[OKXInstrumentType],
) -> None:
    """
    Reject the wildcard at Python config construction, before creating a client.
    """
    account_id = AccountId.from_str("OKX-001")
    error = (
        r"^instrument_types has unsupported value: ANY cannot be used for instrument discovery\. "
        r"Choose SPOT, MARGIN, SWAP, FUTURES, OPTION, or EVENTS$"
    )

    with pytest.raises(ValueError, match=error):
        OKXDataClientConfig(instrument_types=instrument_types)
    with pytest.raises(ValueError, match=error):
        OKXExecutionClientConfig(account_id=account_id, instrument_types=instrument_types)


def test_okx_configs_accept_concrete_instrument_types() -> None:
    """
    Preserve the configured order when selecting multiple concrete products.
    """
    account_id = AccountId.from_str("OKX-001")
    instrument_types = [OKXInstrumentType.SPOT, OKXInstrumentType.SWAP]

    data = OKXDataClientConfig(instrument_types=instrument_types)
    execution = OKXExecutionClientConfig(account_id=account_id, instrument_types=instrument_types)

    assert data.instrument_types == instrument_types
    assert execution.instrument_types == instrument_types


@pytest.mark.parametrize(
    "instrument_types",
    [
        pytest.param([OKXInstrumentType.EVENTS], id="events"),
        pytest.param([OKXInstrumentType.SPOT, OKXInstrumentType.EVENTS], id="mixed"),
    ],
)
def test_okx_events_config_limits_selection_to_data(
    instrument_types: list[OKXInstrumentType],
) -> None:
    """
    Reject EVENTS at config construction, before building a live node.
    """
    assert (
        OKXDataClientConfig(instrument_types=instrument_types).instrument_types == instrument_types
    )

    with pytest.raises(
        ValueError,
        match=r"^instrument_types has unsupported value: OKX EVENTS execution is disabled$",
    ):
        OKXExecutionClientConfig(
            account_id=AccountId.from_str("OKX-001"),
            instrument_types=instrument_types,
        )


def test_live_node_builder_accepts_okx_data_factory() -> None:
    """
    Test live node builder accepts okx data factory.
    """
    trader_id = TraderId.from_str("TESTER-001")

    node = (
        LiveNode.builder("OKX-DATA-PYTEST-001", trader_id, Environment.LIVE)
        .add_data_client(
            None,
            OKXDataClientFactory(),
            OKXDataClientConfig(
                instrument_types=[OKXInstrumentType.OPTION],
                instrument_families=["BTC-USD"],
                environment=OKXEnvironment.DEMO,
            ),
        )
        .build()
    )

    assert node.trader_id == trader_id
    assert node.environment == Environment.LIVE


def test_live_node_builder_accepts_okx_exec_factory() -> None:
    """
    Test live node builder accepts okx exec factory.
    """
    trader_id = TraderId.from_str("TESTER-001")
    account_id = AccountId.from_str("OKX-001")

    node = (
        LiveNode.builder("OKX-EXEC-PYTEST-001", trader_id, Environment.LIVE)
        .with_risk_engine_config(LiveRiskEngineConfig(bypass=True))
        .add_data_client(
            None,
            OKXDataClientFactory(),
            OKXDataClientConfig(
                instrument_types=[OKXInstrumentType.SPOT],
                environment=OKXEnvironment.DEMO,
            ),
        )
        .add_exec_client(
            None,
            OKXExecutionClientFactory(),
            OKXExecutionClientConfig(
                account_id=account_id,
                instrument_types=[OKXInstrumentType.SPOT],
                environment=OKXEnvironment.DEMO,
                api_key=SMOKE_API_KEY,
                api_secret=SMOKE_API_SECRET,
                api_passphrase=SMOKE_API_PASSPHRASE,
            ),
        )
        .build()
    )

    assert node.trader_id == trader_id
    assert node.environment == Environment.LIVE


def test_okx_exec_tester_registers_exec_tester_strategy(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """
    Test okx exec tester registers exec tester strategy.
    """
    captured: dict[str, object] = {}

    def capture_exec_tester_config(**kwargs: Any) -> ExecTesterConfig:
        """
        Capture exec tester config.
        """
        captured["exec_tester_kwargs"] = kwargs
        return ExecTesterConfig(**kwargs)

    class CapturingNode:
        """
        Collect capturing node tests.
        """

        def add_strategy(self, strategy: object) -> None:
            """
            Add strategy.
            """
            captured["strategy"] = strategy

        def run(self) -> None:
            """
            Run.
            """
            captured["node_ran"] = True

    class CapturingBuilder:
        """
        Collect capturing builder tests.
        """

        def with_reconciliation(self, reconciliation: bool) -> "CapturingBuilder":
            """
            With reconciliation.
            """
            captured["reconciliation"] = reconciliation
            return self

        def with_risk_engine_config(self, config: LiveRiskEngineConfig) -> "CapturingBuilder":
            """
            With risk engine config.
            """
            captured["risk_engine_config"] = config
            return self

        def add_data_client(self, *args: object) -> "CapturingBuilder":
            """
            Add data client.
            """
            captured["data_client_args"] = args
            return self

        def add_exec_client(self, *args: object) -> "CapturingBuilder":
            """
            Add exec client.
            """
            captured["exec_client_args"] = args
            return self

        def build(self) -> CapturingNode:
            """
            Build.
            """
            return CapturingNode()

    class CapturingLiveNode:
        """
        Collect capturing live node tests.
        """

        @staticmethod
        def builder(name: str, trader_id: TraderId, environment: Environment) -> CapturingBuilder:
            """
            Builder.
            """
            captured["builder_args"] = (name, trader_id, environment)
            return CapturingBuilder()

    monkeypatch.setattr(okx_exec_tester, "ExecTesterConfig", capture_exec_tester_config)
    monkeypatch.setattr(okx_exec_tester, "LiveNode", CapturingLiveNode)

    okx_exec_tester.main()

    assert isinstance(captured["strategy"], ExecTester)
    assert captured["node_ran"] is True
    kwargs = captured["exec_tester_kwargs"]
    assert isinstance(kwargs, dict)
    assert kwargs["instrument_id"] == okx_exec_tester.INSTRUMENT_ID
    assert kwargs["use_hyphens_in_client_order_ids"] is False
    assert kwargs["enable_limit_buys"] is True
    assert kwargs["enable_limit_sells"] is True
    assert kwargs["dry_run"] is False
