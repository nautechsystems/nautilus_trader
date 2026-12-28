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
Test lighter factories behavior.
"""

import io
import json
import urllib.parse
import urllib.request
from decimal import Decimal
from typing import Any
from unittest.mock import MagicMock

import pytest
from unit.adapters.example_modules import capture_data_tester_main
from unit.adapters.example_modules import capture_exec_tester_main
from unit.adapters.example_modules import load_example_module

from nautilus_trader.adapters import lighter
from nautilus_trader.adapters.lighter import LIGHTER
from nautilus_trader.adapters.lighter import LIGHTER_CLIENT_ID
from nautilus_trader.adapters.lighter import LIGHTER_ROBINHOOD
from nautilus_trader.adapters.lighter import LIGHTER_ROBINHOOD_CLIENT_ID
from nautilus_trader.adapters.lighter import LighterBinaryOptionsConfig
from nautilus_trader.adapters.lighter import LighterDataClientConfig
from nautilus_trader.adapters.lighter import LighterDataClientFactory
from nautilus_trader.adapters.lighter import LighterDeployment
from nautilus_trader.adapters.lighter import LighterEnvironment
from nautilus_trader.adapters.lighter import LighterEventKind
from nautilus_trader.adapters.lighter import LighterExecutionClientConfig
from nautilus_trader.adapters.lighter import LighterExecutionClientFactory
from nautilus_trader.common import Environment
from nautilus_trader.core import NAUTILUS_USER_AGENT
from nautilus_trader.live import LiveNode
from nautilus_trader.live import LiveRiskEngineConfig
from nautilus_trader.model import AccountId
from nautilus_trader.model import ClientId
from nautilus_trader.model import InstrumentId
from nautilus_trader.model import Quantity
from nautilus_trader.model import TimeInForce
from nautilus_trader.model import TraderId
from nautilus_trader.model import Venue
from nautilus_trader.testkit import ExecTester
from nautilus_trader.testkit import ExecTesterConfig
from nautilus_trader.trading import CompositeMarketMaker


lighter_binary_options_data_tester = load_example_module("lighter", "binary_options_data_tester")
lighter_binary_options_exec_tester = load_example_module("lighter", "binary_options_exec_tester")
lighter_exec_tester = load_example_module("lighter", "exec_tester")
lighter_composite_mm = load_example_module("lighter", "nvda_composite_mm")


def test_lighter_composite_mm_scopes_reconciliation_to_target(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """
    Test composite market maker reconciles only its configured target.
    """
    builder = MagicMock()
    builder.with_reconciliation.return_value = builder
    builder.with_exec_engine_config.return_value = builder
    builder.with_delay_post_stop_secs.return_value = builder
    builder.add_data_client.return_value = builder
    builder.add_exec_client.return_value = builder
    node_type = MagicMock()
    node_type.builder.return_value = builder
    monkeypatch.setattr(lighter_composite_mm, "LiveNode", node_type)
    monkeypatch.setattr(lighter_composite_mm, "DATABENTO_API_KEY", "test-api-key")

    lighter_composite_mm.main()

    builder.with_reconciliation.assert_called_once_with(reconciliation=True)
    config = builder.with_exec_engine_config.call_args.args[0]
    assert config.reconciliation is True
    assert config.reconciliation_lookback_mins == 60
    assert config.reconciliation_instrument_ids == [str(lighter_composite_mm.INSTRUMENT_ID)]
    assert (
        str(lighter_composite_mm.SIGNAL_INSTRUMENT_ID) not in config.reconciliation_instrument_ids
    )
    assert "BTC-PERP.LIGHTER" not in config.reconciliation_instrument_ids
    assert config.filter_unclaimed_external_orders is False
    assert config.filter_position_reports is False
    assert config.generate_missing_orders is True
    node = builder.build.return_value
    (strategy,) = node.add_strategy.call_args.args
    assert isinstance(strategy, CompositeMarketMaker)
    strategy_config = strategy.config
    assert strategy_config.instrument_id == lighter_composite_mm.INSTRUMENT_ID
    assert strategy_config.signal_instrument_id == lighter_composite_mm.SIGNAL_INSTRUMENT_ID
    assert strategy_config.signal_skew_factor == 55.0
    node.run.assert_called_once_with()


def test_lighter_binary_options_data_tester_streams_first_expiring_markets(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """
    Test the binary options data tester streams the markets that expire first.
    """
    instrument_ids = [InstrumentId.from_str(f"VD-{i}-{i}-BO.LIGHTER") for i in range(1, 5)]
    request_ids = MagicMock(return_value=instrument_ids)
    monkeypatch.setattr(
        lighter_binary_options_data_tester,
        "request_open_instrument_ids",
        request_ids,
    )

    captured = capture_data_tester_main(monkeypatch, lighter_binary_options_data_tester)

    request_ids.assert_called_once_with(
        environment=LighterEnvironment.TESTNET,
        creator_account_index=11,
        tag=None,
    )
    data_config = captured["data_client_args"][2]
    assert data_config.environment == LighterEnvironment.TESTNET
    assert data_config.binary_options == LighterBinaryOptionsConfig(creator_account_index=11)
    kwargs = captured["data_tester_kwargs"]
    assert kwargs["instrument_ids"] == instrument_ids[:3]
    assert kwargs["subscribe_book_deltas"] is True
    assert kwargs["subscribe_quotes"] is True
    assert kwargs["subscribe_trades"] is True
    assert kwargs["subscribe_instrument_status"] is True
    assert kwargs["subscribe_instrument_close"] is True
    assert captured["run_called"] is True


def test_lighter_binary_options_exec_tester_trades_first_expiring_testnet_market(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """
    Test the binary options exec tester trades the testnet market that expires first.
    """
    instrument_ids = [InstrumentId.from_str(f"VD-{i}-{i}-BO.LIGHTER") for i in range(1, 3)]
    request_ids = MagicMock(return_value=instrument_ids)
    monkeypatch.setattr(
        lighter_binary_options_exec_tester,
        "request_open_instrument_ids",
        request_ids,
    )

    captured = capture_exec_tester_main(monkeypatch, lighter_binary_options_exec_tester)

    request_ids.assert_called_once_with(
        environment=LighterEnvironment.TESTNET,
        creator_account_index=11,
        tag=None,
        min_secs_to_expiry=300,
    )
    binary_options = LighterBinaryOptionsConfig(creator_account_index=11)

    for client_args in (captured["data_client_args"], captured["exec_client_args"]):
        assert client_args[2].environment == LighterEnvironment.TESTNET
        assert client_args[2].binary_options == binary_options
    assert captured["exec_engine_config"].reconciliation_instrument_ids == [str(instrument_ids[0])]
    kwargs = captured["exec_tester_kwargs"]
    assert kwargs["instrument_id"] == instrument_ids[0]
    assert kwargs["external_order_instrument_ids"] == [instrument_ids[0]]
    assert kwargs["order_qty"] == Quantity.from_str("5")
    assert kwargs["open_position_on_start_qty"] == Decimal(5)
    assert kwargs["open_position_time_in_force"] == TimeInForce.IOC
    assert kwargs["close_positions_time_in_force"] == TimeInForce.IOC
    assert kwargs["clamp_to_instrument_price_range"] is True
    assert kwargs["reduce_only_on_stop"] is False
    assert captured["run_called"] is True


def test_lighter_binary_options_discovery_orders_open_markets_across_pages(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """
    Test discovery follows the cursor and orders open markets by expiration.
    """
    now_ms = 1_800_000_000_000

    pages = [
        {
            "events": [
                {
                    "order_books": [
                        market_payload("LATER", 1, now_ms, now_ms + 900_000),
                        market_payload("EXPIRED", 2, now_ms - 2, now_ms),
                        market_payload("SETTLED", 6, now_ms, now_ms + 600_000)
                        | {"status": "settled"},
                        market_payload("FROZEN", 7, now_ms, now_ms + 600_000) | {"is_frozen": True},
                        market_payload("PAYOUT", 8, now_ms, now_ms + 600_000)
                        | {"settlement_cap": 1_000},
                        market_payload("TYPE", 9, now_ms, now_ms + 600_000)
                        | {"settlement_type": None},
                    ],
                },
                {"order_books": None},
            ],
            "next_cursor": "42",
        },
        {
            "events": [
                {"order_books": [market_payload("PENDING", 3, now_ms + 1, now_ms + 600_000)]},
                {"order_books": [market_payload(" sooner", 4, now_ms - 1, now_ms + 300_001)]},
                {"order_books": [market_payload("TOO-SOON", 5, now_ms - 1, now_ms + 300_000)]},
                {"order_books": [market_payload("LATER", 1, now_ms, now_ms + 900_000)]},
            ],
            "next_cursor": "43",
        },
        {"events": [], "next_cursor": "42"},
    ]

    requests = patch_event_pages(monkeypatch, pages, now_ms)

    instrument_ids = lighter_binary_options_data_tester.request_open_instrument_ids(
        environment=LighterEnvironment.MAINNET,
        creator_account_index=None,
        tag="eth-updown-15m",
        min_secs_to_expiry=300,
    )

    assert instrument_ids == [
        InstrumentId.from_str("SOONER-4-BO.LIGHTER"),
        InstrumentId.from_str("LATER-1-BO.LIGHTER"),
    ]
    urls = [urllib.parse.urlparse(request.full_url) for request in requests]
    assert [(url.netloc, url.path) for url in urls] == [
        ("mainnet.zklighter.elliot.ai", "/api/v1/events"),
    ] * 3
    first_query = {"tag": "eth-updown-15m", "active": "true", "limit": "100"}
    assert [dict(urllib.parse.parse_qsl(url.query)) for url in urls] == [
        first_query,
        first_query | {"cursor": "42"},
        first_query | {"cursor": "43"},
    ]
    assert [request.get_header("User-agent") for request in requests] == [NAUTILUS_USER_AGENT] * 3


def test_lighter_binary_options_discovery_raises_without_open_markets(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """
    Test discovery sends the creator filter and raises when no market is open.
    """
    requests = patch_event_pages(monkeypatch, [{"events": None}], now_ms=1_800_000_000_000)

    with pytest.raises(RuntimeError, match="No open binary option markets"):
        lighter_binary_options_data_tester.request_open_instrument_ids(
            environment=LighterEnvironment.TESTNET,
            creator_account_index=11,
            tag=None,
        )

    url = urllib.parse.urlparse(requests[0].full_url)
    assert url.netloc == "api.testnet.lighter.xyz"
    assert dict(urllib.parse.parse_qsl(url.query)) == {
        "creator_account_index": "11",
        "active": "true",
        "limit": "100",
    }


def test_lighter_binary_options_discovery_raises_on_failed_page(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """
    Test discovery raises when a later page fails instead of returning a partial list.
    """
    now_ms = 1_800_000_000_000

    pages = [
        {
            "events": [{"order_books": [market_payload("OPEN", 1, now_ms, now_ms + 900_000)]}],
            "next_cursor": "42",
        },
        {"code": 21500, "message": "internal server error"},
    ]

    patch_event_pages(monkeypatch, pages, now_ms)

    with pytest.raises(RuntimeError, match="internal server error"):
        lighter_binary_options_data_tester.request_open_instrument_ids(
            environment=LighterEnvironment.TESTNET,
            creator_account_index=11,
            tag=None,
        )


def market_payload(symbol: str, market_id: int, start_ms: int, end_ms: int) -> dict[str, object]:
    """
    Return the event order book fields that discovery reads.
    """
    return {
        "symbol": symbol,
        "market_id": market_id,
        "start_timestamp": start_ms,
        "end_timestamp": end_ms,
        "status": "active",
        "is_frozen": False,
        "settlement_type": 0,
        "settlement_cap": 100,
        "price_decimals": 2,
    }


def patch_event_pages(
    monkeypatch: pytest.MonkeyPatch,
    pages: list[dict[str, object]],
    now_ms: int,
) -> list[urllib.request.Request]:
    """
    Serve event pages one second apart, ending at `now_ms`, and return the requests.
    """
    requests: list[urllib.request.Request] = []
    responses = iter(pages)

    def urlopen(request: urllib.request.Request, timeout: int) -> io.BytesIO:
        assert timeout == 10
        requests.append(request)
        return io.BytesIO(json.dumps({"code": 200} | next(responses)).encode())

    module = lighter_binary_options_data_tester
    monkeypatch.setattr(module.urllib.request, "urlopen", urlopen)
    monkeypatch.setattr(
        module.time,
        "time",
        lambda: now_ms / 1_000 - (len(pages) - len(requests)),
    )
    return requests


def test_lighter_facade_exports_integrator_revocation() -> None:
    """
    Test lighter facade exports integrator revocation.
    """
    assert "revoke_lighter_integrator" in lighter.__all__
    assert callable(lighter.revoke_lighter_integrator)


def test_lighter_factories_expose_python_names() -> None:
    """
    Test lighter factories expose python names.
    """
    data_factory = LighterDataClientFactory()
    exec_factory = LighterExecutionClientFactory()

    assert data_factory.name() == LIGHTER
    assert exec_factory.name() == LIGHTER


def test_lighter_configs_expose_deployment_and_custom_venue() -> None:
    """
    Test Lighter configs expose deployment and custom venue.
    """
    venue = Venue.from_str("LIGHTER_CUSTOM")
    account_id = AccountId.from_str("LIGHTER_CUSTOM-001")

    data_config = LighterDataClientConfig(
        deployment=LighterDeployment.ROBINHOOD,
        venue=venue,
    )

    exec_config = LighterExecutionClientConfig(
        account_id=account_id,
        deployment=LighterDeployment.ROBINHOOD,
        venue=venue,
    )

    assert LIGHTER_ROBINHOOD == "LIGHTER_ROBINHOOD"
    assert ClientId.from_str(LIGHTER) == LIGHTER_CLIENT_ID
    assert ClientId.from_str(LIGHTER_ROBINHOOD) == LIGHTER_ROBINHOOD_CLIENT_ID
    assert data_config.deployment == LighterDeployment.ROBINHOOD
    assert data_config.venue == venue
    assert exec_config.deployment == LighterDeployment.ROBINHOOD
    assert exec_config.venue == venue
    assert data_config.binary_options is None
    assert exec_config.binary_options is None


def test_lighter_binary_options_config_in_python_and_live_node() -> None:
    """
    Test Lighter binary options discovery config in Python and LiveNode builder.
    """
    assert "LighterBinaryOptionsConfig" in lighter.__all__
    assert "LighterEventKind" in lighter.__all__

    bo_config = LighterBinaryOptionsConfig(
        creator_account_index=11,
        operator_account_index=17,
        market_deployer="example",
        tag="eth-updown-15m",
        event_kind=LighterEventKind.RECURRENT,
        market_ids=[4249],
        active=None,
    )

    assert bo_config.creator_account_index == 11
    assert bo_config.operator_account_index == 17
    assert bo_config.market_deployer == "example"
    assert bo_config.tag == "eth-updown-15m"
    assert bo_config.event_kind == LighterEventKind.RECURRENT
    assert bo_config.market_ids == [4249]
    assert bo_config.active is None

    data_config = LighterDataClientConfig(
        environment=LighterEnvironment.TESTNET,
        binary_options=bo_config,
    )

    exec_config = LighterExecutionClientConfig(
        account_id=AccountId.from_str("LIGHTER-001"),
        environment=LighterEnvironment.TESTNET,
        binary_options=bo_config,
    )

    assert data_config.binary_options == bo_config
    assert exec_config.binary_options == bo_config

    with pytest.raises(ValueError, match="Lighter Core deployment"):
        LighterDataClientConfig(
            deployment=LighterDeployment.ROBINHOOD,
            binary_options=bo_config,
        )

    with pytest.raises(ValueError, match="Lighter Core deployment"):
        LighterExecutionClientConfig(
            account_id=AccountId.from_str("LIGHTER_ROBINHOOD-001"),
            deployment=LighterDeployment.ROBINHOOD,
            binary_options=bo_config,
        )

    trader_id = TraderId.from_str("TESTER-001")
    node = (
        LiveNode.builder("LIGHTER-BO-PYTEST-001", trader_id, Environment.LIVE)
        .with_risk_engine_config(LiveRiskEngineConfig(bypass=True))
        .with_reconciliation(False)
        .add_data_client(None, LighterDataClientFactory(), data_config)
        .add_exec_client(None, LighterExecutionClientFactory(), exec_config)
        .build()
    )
    assert node.trader_id == trader_id


def test_live_node_builder_accepts_lighter_data_factory() -> None:
    """
    Test live node builder accepts lighter data factory.
    """
    trader_id = TraderId.from_str("TESTER-001")

    node = (
        LiveNode.builder("LIGHTER-DATA-PYTEST-001", trader_id, Environment.LIVE)
        .add_data_client(
            None,
            LighterDataClientFactory(),
            LighterDataClientConfig(environment=LighterEnvironment.TESTNET),
        )
        .build()
    )

    assert node.trader_id == trader_id
    assert node.environment == Environment.LIVE


def test_live_node_builder_accepts_lighter_exec_factory() -> None:
    """
    Test live node builder accepts lighter exec factory.
    """
    trader_id = TraderId.from_str("TESTER-001")
    account_id = AccountId.from_str("LIGHTER-001")

    node = (
        LiveNode.builder("LIGHTER-EXEC-PYTEST-001", trader_id, Environment.LIVE)
        .with_risk_engine_config(LiveRiskEngineConfig(bypass=True))
        .add_data_client(
            None,
            LighterDataClientFactory(),
            LighterDataClientConfig(environment=LighterEnvironment.TESTNET),
        )
        .add_exec_client(
            None,
            LighterExecutionClientFactory(),
            LighterExecutionClientConfig(
                account_id=account_id,
                environment=LighterEnvironment.TESTNET,
            ),
        )
        .build()
    )

    assert node.trader_id == trader_id
    assert node.environment == Environment.LIVE


def test_live_node_accepts_lighter_and_robinhood_clients() -> None:
    """
    Test live node accepts Lighter and Robinhood data and execution clients together.
    """
    trader_id = TraderId.from_str("TESTER-001")

    node = (
        LiveNode.builder("LIGHTER-DUAL-EXEC-PYTEST-001", trader_id, Environment.LIVE)
        .with_risk_engine_config(LiveRiskEngineConfig(bypass=True))
        .with_reconciliation(False)
        .add_data_client(
            LIGHTER,
            LighterDataClientFactory(),
            LighterDataClientConfig(environment=LighterEnvironment.TESTNET),
        )
        .add_data_client(
            LIGHTER_ROBINHOOD,
            LighterDataClientFactory(),
            LighterDataClientConfig(
                environment=LighterEnvironment.TESTNET,
                deployment=LighterDeployment.ROBINHOOD,
            ),
        )
        .add_exec_client(
            LIGHTER,
            LighterExecutionClientFactory(),
            LighterExecutionClientConfig(
                account_id=AccountId.from_str("LIGHTER-001"),
                environment=LighterEnvironment.TESTNET,
            ),
        )
        .add_exec_client(
            LIGHTER_ROBINHOOD,
            LighterExecutionClientFactory(),
            LighterExecutionClientConfig(
                account_id=AccountId.from_str("LIGHTER_ROBINHOOD-001"),
                environment=LighterEnvironment.TESTNET,
                deployment=LighterDeployment.ROBINHOOD,
            ),
        )
        .build()
    )

    assert node.trader_id == trader_id
    assert node.environment == Environment.LIVE


def test_lighter_exec_tester_runs_live_orders_by_default(  # noqa: C901
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """
    Test lighter exec tester runs live orders by default.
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

        def with_exec_engine_config(self, config: object) -> "CapturingBuilder":
            """
            With exec engine config.
            """
            captured["exec_engine_config"] = config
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

    monkeypatch.setattr(lighter_exec_tester, "ExecTesterConfig", capture_exec_tester_config)
    monkeypatch.setattr(lighter_exec_tester, "LiveNode", CapturingLiveNode)

    lighter_exec_tester.main()

    assert isinstance(captured["strategy"], ExecTester)
    assert captured["reconciliation"] is True
    assert captured["node_ran"] is True
    data_client_args = captured["data_client_args"]
    exec_client_args = captured["exec_client_args"]
    assert isinstance(data_client_args, tuple)
    assert isinstance(exec_client_args, tuple)
    assert data_client_args[0] == lighter_exec_tester.VENUE
    assert exec_client_args[0] == lighter_exec_tester.VENUE
    kwargs = captured["exec_tester_kwargs"]
    assert isinstance(kwargs, dict)
    assert kwargs["enable_limit_buys"] is True
    assert kwargs["enable_limit_sells"] is True
    assert kwargs["use_post_only"] is True
    assert kwargs["dry_run"] is False
