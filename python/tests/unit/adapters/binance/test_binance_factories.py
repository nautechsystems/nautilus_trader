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
Test binance factories behavior.
"""

import re

import pytest
from unit.adapters.example_modules import capture_data_tester_main
from unit.adapters.example_modules import capture_exec_tester_main
from unit.adapters.example_modules import load_example_module

from nautilus_trader.adapters.binance import BinanceDataClientConfig
from nautilus_trader.adapters.binance import BinanceDataClientFactory
from nautilus_trader.adapters.binance import BinanceEnvironment
from nautilus_trader.adapters.binance import BinanceExecutionClientConfig
from nautilus_trader.adapters.binance import BinanceExecutionClientFactory
from nautilus_trader.adapters.binance import BinanceMarginType
from nautilus_trader.adapters.binance import BinanceProductType
from nautilus_trader.adapters.binance import BinanceSpotMarketDataMode
from nautilus_trader.common import Environment
from nautilus_trader.live import LiveNode
from nautilus_trader.live import LiveRiskEngineConfig
from nautilus_trader.model import AccountId
from nautilus_trader.model import TraderId


BINANCE = "BINANCE"
SMOKE_API_KEY = "test_key"
SMOKE_API_SECRET = "test_secret"
binance_data_tester = load_example_module("binance", "data_tester")
binance_exec_tester = load_example_module("binance", "exec_tester")


def test_binance_factories_expose_python_names() -> None:
    """
    Test binance factories expose python names.
    """
    assert BinanceDataClientFactory().name() == BINANCE
    assert BinanceExecutionClientFactory().name() == BINANCE


def test_binance_config_proxy_readback_exposes_presence_only() -> None:
    """
    Test binance config proxy readback exposes presence only.
    """
    proxy_url = "http://user:password@proxy.example.test"
    data_config = BinanceDataClientConfig(proxy_url=proxy_url)
    data_config_without_proxy = BinanceDataClientConfig()

    exec_config = BinanceExecutionClientConfig(
        account_id=AccountId("BINANCE-001"),
        proxy_url=proxy_url,
    )

    assert data_config.has_proxy_url is True
    assert data_config_without_proxy.has_proxy_url is False
    assert exec_config.has_proxy_url is True
    assert not hasattr(data_config, "proxy_url")
    assert not hasattr(exec_config, "proxy_url")
    assert proxy_url not in repr(data_config)
    assert proxy_url not in repr(exec_config)


@pytest.mark.parametrize("product_type", [BinanceProductType.USD_M, BinanceProductType.COIN_M])
@pytest.mark.parametrize(
    ("leverages", "margin_types", "expected"),
    [
        ({"BTCUSDT": 0}, None, 'futures_leverages["BTCUSDT"] must be greater than 0'),
        ({"": 17}, None, 'futures_leverages[""] symbol must not be blank'),
        ({" \t": 17}, None, r'futures_leverages[" \t"] symbol must not be blank'),
        (
            {"BTCUSDT": 17},
            {"BTCUSDT": BinanceMarginType.UNKNOWN},
            'futures_margin_types["BTCUSDT"] must specify cross or isolated margin',
        ),
        (None, {"": BinanceMarginType.CROSS}, 'futures_margin_types[""] symbol must not be blank'),
        (
            None,
            {"  ": BinanceMarginType.ISOLATED},
            'futures_margin_types["  "] symbol must not be blank',
        ),
    ],
)
def test_binance_exec_config_rejects_invalid_futures_settings(
    product_type: BinanceProductType,
    leverages: dict[str, int] | None,
    margin_types: dict[str, BinanceMarginType] | None,
    expected: str,
) -> None:
    """
    Check that invalid leverage and margin entries report the setting and symbol.
    """
    with pytest.raises(ValueError, match=rf"^{re.escape(expected)}$"):
        BinanceExecutionClientConfig(
            account_id=AccountId("BINANCE-001"),
            product_type=product_type,
            futures_leverages=leverages,
            futures_margin_types=margin_types,
        )


@pytest.mark.parametrize(
    ("product_type", "symbol", "margin_type"),
    [
        (BinanceProductType.USD_M, "BTCUSDT", BinanceMarginType.ISOLATED),
        (BinanceProductType.COIN_M, "BTCUSD_PERP", BinanceMarginType.CROSS),
    ],
)
def test_binance_exec_config_preserves_futures_settings(
    product_type: BinanceProductType,
    symbol: str,
    margin_type: BinanceMarginType,
) -> None:
    """
    Check that valid Futures settings survive construction.
    """
    config = BinanceExecutionClientConfig(
        account_id=AccountId("BINANCE-001"),
        product_type=product_type,
        futures_leverages={symbol: 17},
        futures_margin_types={symbol: margin_type},
    )

    assert config.futures_leverages == {symbol: 17}
    assert config.futures_margin_types == {symbol: margin_type}


def test_binance_exec_config_rejects_coinm_trade_lite() -> None:
    """
    Check that setting use_trade_lite to True for COIN-M raises ValueError.
    """
    with pytest.raises(
        ValueError,
        match=r"^use_trade_lite is not supported for COIN-M Futures clients$",
    ):
        BinanceExecutionClientConfig(
            account_id=AccountId("BINANCE-001"),
            product_type=BinanceProductType.COIN_M,
            use_trade_lite=True,
        )


@pytest.mark.parametrize("product_type", [BinanceProductType.USD_M, BinanceProductType.COIN_M])
def test_binance_exec_config_defaults_trade_lite_to_false(product_type: BinanceProductType) -> None:
    """
    Check that both Futures products default use_trade_lite to False.
    """
    config = BinanceExecutionClientConfig(
        account_id=AccountId("BINANCE-001"),
        product_type=product_type,
    )

    assert config.product_type == product_type
    assert config.use_trade_lite is False


@pytest.mark.parametrize(
    ("product_type", "use_trade_lite"),
    [
        (BinanceProductType.COIN_M, False),
        (BinanceProductType.USD_M, False),
        (BinanceProductType.USD_M, True),
        (BinanceProductType.SPOT, True),
        (BinanceProductType.MARGIN, True),
        (BinanceProductType.OPTIONS, True),
    ],
)
def test_binance_exec_config_preserves_trade_lite(
    product_type: BinanceProductType,
    use_trade_lite: bool,
) -> None:
    """
    Check that the config preserves explicit use_trade_lite values for each product.
    """
    config = BinanceExecutionClientConfig(
        account_id=AccountId("BINANCE-001"),
        product_type=product_type,
        use_trade_lite=use_trade_lite,
    )

    assert config.product_type == product_type
    assert config.use_trade_lite is use_trade_lite


@pytest.mark.parametrize(
    ("api_key", "api_secret", "env_key", "env_secret", "field"),
    [
        ("", None, SMOKE_API_KEY, SMOKE_API_SECRET, "api_key"),
        ("", SMOKE_API_SECRET, SMOKE_API_KEY, SMOKE_API_SECRET, "api_key"),
        (SMOKE_API_KEY, " \t", SMOKE_API_KEY, SMOKE_API_SECRET, "api_secret"),
        (None, None, "\n", SMOKE_API_SECRET, "api_key"),
        (None, None, SMOKE_API_KEY, " ", "api_secret"),
        (None, None, None, "\t", "api_secret"),
    ],
)
def test_binance_spot_sbe_rejects_blank_credentials(
    monkeypatch: pytest.MonkeyPatch,
    api_key: str | None,
    api_secret: str | None,
    env_key: str | None,
    env_secret: str,
    field: str,
) -> None:
    """
    Spot SBE rejects a blank credential even when the other field is missing.
    """
    if env_key is None:
        monkeypatch.delenv("BINANCE_TESTNET_API_KEY", raising=False)
    else:
        monkeypatch.setenv("BINANCE_TESTNET_API_KEY", env_key)
    monkeypatch.setenv("BINANCE_TESTNET_API_SECRET", env_secret)

    config = BinanceDataClientConfig(
        environment=BinanceEnvironment.TESTNET,
        api_key=api_key,
        api_secret=api_secret,
    )

    builder = LiveNode.builder("BINANCE-DATA", TraderId("TESTER-001"), Environment.SANDBOX)
    builder = builder.add_data_client(None, BinanceDataClientFactory(), config)

    with pytest.raises(RuntimeError, match=rf"^`{field}` must not be blank$"):
        builder.build()


@pytest.mark.parametrize(
    "product_type",
    [BinanceProductType.SPOT, BinanceProductType.USD_M, BinanceProductType.COIN_M],
)
@pytest.mark.parametrize(
    ("api_key", "api_secret", "field"),
    [(" ", None, "api_key"), (None, "", "api_secret")],
)
def test_binance_execution_rejects_blank_override(
    monkeypatch: pytest.MonkeyPatch,
    product_type: BinanceProductType,
    api_key: str | None,
    api_secret: str | None,
    field: str,
) -> None:
    """
    A blank execution credential overrides a populated environment variable.
    """
    monkeypatch.setenv("BINANCE_DEMO_API_KEY", SMOKE_API_KEY)
    monkeypatch.setenv("BINANCE_DEMO_API_SECRET", SMOKE_API_SECRET)

    config = BinanceExecutionClientConfig(
        account_id=AccountId("BINANCE-001"),
        product_type=product_type,
        environment=BinanceEnvironment.DEMO,
        api_key=api_key,
        api_secret=api_secret,
    )

    builder = LiveNode.builder("BINANCE-EXEC", TraderId("TESTER-001"), Environment.SANDBOX)
    builder = builder.add_exec_client(None, BinanceExecutionClientFactory(), config)

    with pytest.raises(RuntimeError, match=rf"^`{field}` must not be blank$"):
        builder.build()


@pytest.mark.parametrize(
    "product_type",
    [BinanceProductType.SPOT, BinanceProductType.USD_M, BinanceProductType.COIN_M],
)
def test_binance_data_rejects_incomplete_credentials(
    monkeypatch: pytest.MonkeyPatch,
    product_type: BinanceProductType,
) -> None:
    """
    Data clients reject a configured key paired with an environment-only secret.
    """
    monkeypatch.setenv("BINANCE_DEMO_API_SECRET", SMOKE_API_SECRET)

    config = BinanceDataClientConfig(
        product_type=product_type,
        environment=BinanceEnvironment.DEMO,
        api_key=SMOKE_API_KEY,
    )

    builder = LiveNode.builder("BINANCE-DATA", TraderId("TESTER-001"), Environment.SANDBOX)
    builder = builder.add_data_client(None, BinanceDataClientFactory(), config)

    with pytest.raises(RuntimeError, match=r"^Missing API credentials$"):
        builder.build()


@pytest.mark.parametrize(
    ("product_type", "mode"),
    [
        (BinanceProductType.SPOT, BinanceSpotMarketDataMode.Sbe),
        (BinanceProductType.SPOT, BinanceSpotMarketDataMode.Json),
        (BinanceProductType.USD_M, BinanceSpotMarketDataMode.Json),
        (BinanceProductType.COIN_M, BinanceSpotMarketDataMode.Json),
    ],
)
def test_live_node_builder_accepts_binance_data_factory(
    monkeypatch: pytest.MonkeyPatch,
    product_type: BinanceProductType,
    mode: BinanceSpotMarketDataMode,
) -> None:
    """
    Test live node builder accepts binance data factory.
    """
    trader_id = TraderId.from_str("TESTER-001")
    monkeypatch.delenv("BINANCE_API_SECRET", raising=False)
    if mode == BinanceSpotMarketDataMode.Sbe:
        monkeypatch.delenv("BINANCE_API_KEY", raising=False)
    else:
        monkeypatch.setenv("BINANCE_API_KEY", " ")

    node = (
        LiveNode.builder("BINANCE-DATA-PYTEST-001", trader_id, Environment.LIVE)
        .add_data_client(
            None,
            BinanceDataClientFactory(),
            BinanceDataClientConfig(
                product_type=product_type,
                spot_market_data_mode=mode,
                environment=BinanceEnvironment.LIVE,
            ),
        )
        .build()
    )

    assert node.trader_id == trader_id
    assert node.environment == Environment.LIVE


def test_live_node_builder_accepts_binance_exec_factory(monkeypatch: pytest.MonkeyPatch) -> None:
    """
    Test live node builder accepts binance exec factory.
    """
    trader_id = TraderId.from_str("TESTER-001")
    account_id = AccountId.from_str("BINANCE-001")
    monkeypatch.delenv("BINANCE_API_KEY", raising=False)
    monkeypatch.delenv("BINANCE_API_SECRET", raising=False)

    node = (
        LiveNode.builder("BINANCE-EXEC-PYTEST-001", trader_id, Environment.LIVE)
        .with_risk_engine_config(LiveRiskEngineConfig(bypass=True))
        .add_data_client(
            None,
            BinanceDataClientFactory(),
            BinanceDataClientConfig(
                product_type=BinanceProductType.SPOT,
                environment=BinanceEnvironment.LIVE,
            ),
        )
        .add_exec_client(
            None,
            BinanceExecutionClientFactory(),
            BinanceExecutionClientConfig(
                account_id=account_id,
                product_type=BinanceProductType.SPOT,
                environment=BinanceEnvironment.LIVE,
                api_key=SMOKE_API_KEY,
                api_secret=SMOKE_API_SECRET,
            ),
        )
        .build()
    )

    assert node.trader_id == trader_id
    assert node.environment == Environment.LIVE


def test_binance_data_tester_runs(monkeypatch: pytest.MonkeyPatch) -> None:
    """
    Test binance data tester runs.
    """
    captured = capture_data_tester_main(monkeypatch, binance_data_tester)
    kwargs = captured["data_tester_kwargs"]
    _, _, config = captured["data_client_args"]

    assert isinstance(kwargs, dict)
    assert isinstance(config, BinanceDataClientConfig)
    assert config.spot_market_data_mode == BinanceSpotMarketDataMode.Json
    assert kwargs["subscribe_book_at_interval"] is True
    assert captured["run_called"] is True


def test_binance_exec_tester_runs_live_orders(monkeypatch: pytest.MonkeyPatch) -> None:
    """
    Test binance exec tester runs live orders.
    """
    captured = capture_exec_tester_main(monkeypatch, binance_exec_tester)
    kwargs = captured["exec_tester_kwargs"]

    assert isinstance(kwargs, dict)
    assert kwargs["dry_run"] is False
    assert kwargs["enable_limit_buys"] is True
    assert kwargs["enable_limit_sells"] is False  # Spot sells require holding the base currency
    assert captured["run_called"] is True
