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
Test hyperliquid factories behavior.
"""

import pytest
from unit.adapters.example_modules import capture_data_tester_main
from unit.adapters.example_modules import capture_exec_tester_main
from unit.adapters.example_modules import load_example_module

from nautilus_trader.adapters.hyperliquid import HyperliquidDataClientConfig
from nautilus_trader.adapters.hyperliquid import HyperliquidDataClientFactory
from nautilus_trader.adapters.hyperliquid import HyperliquidEnvironment
from nautilus_trader.adapters.hyperliquid import HyperliquidExecutionClientConfig
from nautilus_trader.adapters.hyperliquid import HyperliquidExecutionClientFactory
from nautilus_trader.adapters.hyperliquid import HyperliquidHttpClient
from nautilus_trader.adapters.hyperliquid import HyperliquidProductType
from nautilus_trader.adapters.hyperliquid import hyperliquid_resolve_execution_account_address
from nautilus_trader.common import Environment
from nautilus_trader.live import LiveNode
from nautilus_trader.live import LiveRiskEngineConfig
from nautilus_trader.model import AccountId
from nautilus_trader.model import TraderId


HYPERLIQUID = "HYPERLIQUID"
SMOKE_PRIVATE_KEY = "0x0000000000000000000000000000000000000000000000000000000000000001"
hyperliquid_data_tester = load_example_module("hyperliquid", "data_tester")
hyperliquid_exec_tester = load_example_module("hyperliquid", "exec_tester")


def test_hyperliquid_factories_expose_python_names() -> None:
    """
    Test hyperliquid factories expose python names.
    """
    assert HyperliquidDataClientFactory().name() == HYPERLIQUID
    assert HyperliquidExecutionClientFactory().name() == HYPERLIQUID


def test_resolve_execution_account_address_prefers_explicit_account() -> None:
    """
    Test resolve execution account address prefers explicit account.
    """
    account_address = "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"

    resolved = hyperliquid_resolve_execution_account_address(
        vault_address=" 0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb ",
        account_address=f" {account_address} ",
        environment=HyperliquidEnvironment.MAINNET,
    )

    assert resolved == account_address


def test_resolve_execution_account_address_uses_vault_fallback() -> None:
    """
    Test resolve execution account address uses vault fallback.
    """
    vault_address = "0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"

    resolved = hyperliquid_resolve_execution_account_address(
        vault_address=f" {vault_address} ",
        environment=HyperliquidEnvironment.MAINNET,
    )

    assert resolved == vault_address


def test_resolve_execution_account_address_rejects_invalid_vault() -> None:
    """
    Test resolve execution account address rejects invalid vault.
    """
    with pytest.raises(ValueError, match="Vault address must be 20 bytes of valid hex"):
        hyperliquid_resolve_execution_account_address(
            vault_address="0xinvalid",
            environment=HyperliquidEnvironment.MAINNET,
        )


def test_live_node_builder_accepts_hyperliquid_data_factory() -> None:
    """
    Test live node builder accepts hyperliquid data factory.
    """
    trader_id = TraderId.from_str("TESTER-001")

    node = (
        LiveNode.builder("HYPERLIQUID-DATA-PYTEST-001", trader_id, Environment.LIVE)
        .add_data_client(
            None,
            HyperliquidDataClientFactory(),
            HyperliquidDataClientConfig(environment=HyperliquidEnvironment.MAINNET),
        )
        .build()
    )

    assert node.trader_id == trader_id
    assert node.environment == Environment.LIVE


def test_live_node_builder_accepts_hyperliquid_exec_factory() -> None:
    """
    Test live node builder accepts hyperliquid exec factory.
    """
    trader_id = TraderId.from_str("TESTER-001")
    account_id = AccountId.from_str("HYPERLIQUID-001")

    node = (
        LiveNode.builder("HYPERLIQUID-EXEC-PYTEST-001", trader_id, Environment.LIVE)
        .with_risk_engine_config(LiveRiskEngineConfig(bypass=True))
        .add_data_client(
            None,
            HyperliquidDataClientFactory(),
            HyperliquidDataClientConfig(environment=HyperliquidEnvironment.MAINNET),
        )
        .add_exec_client(
            None,
            HyperliquidExecutionClientFactory(),
            HyperliquidExecutionClientConfig(
                account_id,
                private_key=SMOKE_PRIVATE_KEY,
                environment=HyperliquidEnvironment.MAINNET,
            ),
        )
        .build()
    )

    assert node.trader_id == trader_id
    assert node.environment == Environment.LIVE


def test_hyperliquid_data_tester_runs(monkeypatch: pytest.MonkeyPatch) -> None:
    """
    Test hyperliquid data tester runs.
    """
    captured = capture_data_tester_main(monkeypatch, hyperliquid_data_tester)
    kwargs = captured["data_tester_kwargs"]

    assert isinstance(kwargs, dict)
    assert kwargs["subscribe_funding_rates"] is True
    assert captured["run_called"] is True


def test_hyperliquid_exec_tester_runs_live_orders(monkeypatch: pytest.MonkeyPatch) -> None:
    """
    Test hyperliquid exec tester runs live orders.
    """
    captured = capture_exec_tester_main(monkeypatch, hyperliquid_exec_tester)
    kwargs = captured["exec_tester_kwargs"]
    exec_engine_config = captured["exec_engine_config"]

    assert isinstance(kwargs, dict)
    assert exec_engine_config.reconciliation_lookback_mins == 1440
    assert kwargs["dry_run"] is False
    assert kwargs["enable_limit_buys"] is True
    assert kwargs["enable_limit_sells"] is True
    assert captured["run_called"] is True


@pytest.mark.parametrize("explicit_none", [False, True])
def test_execution_product_scope_defaults(explicit_none: bool) -> None:
    """
    Omitted and None scopes preserve all execution products.
    """
    config = (
        HyperliquidExecutionClientConfig(product_types=None)
        if explicit_none
        else HyperliquidExecutionClientConfig()
    )
    assert config.product_types == [
        HyperliquidProductType.PERP,
        HyperliquidProductType.SPOT,
        HyperliquidProductType.OUTCOME,
    ]


@pytest.mark.parametrize(
    "product",
    [HyperliquidProductType.PERP, HyperliquidProductType.SPOT, HyperliquidProductType.OUTCOME],
)
def test_execution_product_scope(product: HyperliquidProductType) -> None:
    """
    Preserve an explicit product scope at the Python boundary.
    """
    config = HyperliquidExecutionClientConfig(product_types=[product])
    assert config.product_types == [product]


def test_live_node_builder_rejects_empty_execution_product_scope() -> None:
    """
    Reject an empty scope through the Python execution factory.
    """
    builder = LiveNode.builder(
        "HYPERLIQUID-EMPTY-SCOPE-PYTEST-001",
        TraderId.from_str("TESTER-001"),
        Environment.LIVE,
    ).add_exec_client(
        None,
        HyperliquidExecutionClientFactory(),
        HyperliquidExecutionClientConfig(private_key=SMOKE_PRIVATE_KEY, product_types=[]),
    )

    with pytest.raises(RuntimeError, match="Execution product_types must not be empty"):
        builder.build()


HYPERLIQUID_ENV_VARS = (
    "HYPERLIQUID_ACCOUNT_ADDRESS",
    "HYPERLIQUID_PK",
    "HYPERLIQUID_TESTNET",
    "HYPERLIQUID_TESTNET_PK",
    "HYPERLIQUID_TESTNET_VAULT",
    "HYPERLIQUID_VAULT",
)


@pytest.fixture
def hyperliquid_http_client(monkeypatch: pytest.MonkeyPatch) -> HyperliquidHttpClient:
    """
    Create a HyperliquidHttpClient isolated from ambient credentials.
    """
    for var in HYPERLIQUID_ENV_VARS:
        monkeypatch.delenv(var, raising=False)
    return HyperliquidHttpClient()


def test_hyperliquid_http_client_rejects_invalid_account_id(
    hyperliquid_http_client: HyperliquidHttpClient,
) -> None:
    """
    Reject invalid account IDs in HyperliquidHttpClient.set_account_id.
    """
    with pytest.raises(ValueError, match="did not contain '-'"):
        hyperliquid_http_client.set_account_id("invalid")


@pytest.mark.parametrize(
    "method",
    [
        "request_order_status_reports",
        "request_fill_reports",
        "request_position_status_reports",
        "request_spot_position_status_reports",
    ],
)
def test_hyperliquid_http_client_rejects_invalid_instrument_id(
    hyperliquid_http_client: HyperliquidHttpClient,
    method: str,
) -> None:
    """
    Reject invalid instrument ID strings in HyperliquidHttpClient report requests.
    """
    with pytest.raises(ValueError, match=r"invalid `InstrumentId` value"):
        getattr(hyperliquid_http_client, method)("invalid")


@pytest.mark.parametrize(
    "kwargs",
    [
        {"venue_order_id": ""},
        {"client_order_id": ""},
    ],
)
def test_hyperliquid_http_client_rejects_invalid_order_ids(
    hyperliquid_http_client: HyperliquidHttpClient,
    kwargs: dict[str, str],
) -> None:
    """
    Reject invalid venue or client order IDs in order status reports.
    """
    with pytest.raises(ValueError, match=r"empty|whitespace|invalid"):
        hyperliquid_http_client.request_order_status_report(**kwargs)
