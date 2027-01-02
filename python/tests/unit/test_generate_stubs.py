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
Test generate stubs behavior.
"""

from __future__ import annotations

import ast
import importlib
import importlib.util
import inspect
import keyword
import os
import re
import sys
from pathlib import Path
from types import ClassMethodDescriptorType

import pytest


WORKSPACE_ROOT = Path(__file__).resolve().parents[3]


def _load_module(module_path: Path, module_name: str) -> object:
    spec = importlib.util.spec_from_file_location(module_name, module_path)
    module = importlib.util.module_from_spec(spec)
    assert spec is not None
    assert spec.loader is not None
    sys.modules[module_name] = module
    spec.loader.exec_module(module)
    return module


generate_stubs = _load_module(
    WORKSPACE_ROOT / "python" / "generate_stubs.py",
    "generate_stubs_module",
)
check_pyo3_names = _load_module(
    WORKSPACE_ROOT / ".pre-commit-hooks" / "check_pyo3_names.py",
    "check_pyo3_names_module",
)


@pytest.mark.parametrize(
    ("platform", "shared", "libdir", "existing", "expected_var", "expected_value"),
    [
        ("linux", 1, "/uv/lib", None, "LD_LIBRARY_PATH", "/uv/lib"),
        ("linux", 1, "/uv/lib", "/existing", "LD_LIBRARY_PATH", f"/uv/lib{os.pathsep}/existing"),
        ("darwin", 1, "/uv/lib", None, "DYLD_LIBRARY_PATH", "/uv/lib"),
        ("win32", 1, "/uv/lib", None, None, None),
        ("linux", 0, "/uv/lib", None, None, None),
        ("linux", 1, None, None, None, None),
    ],
)
def test_python_libdir_env_sets_loader_path(
    monkeypatch: pytest.MonkeyPatch,
    platform: object,
    shared: object,
    libdir: object,
    existing: object,
    expected_var: object,
    expected_value: object,
) -> None:
    """
    Test python libdir env sets loader path.
    """
    # Arrange
    monkeypatch.setattr(generate_stubs.sys, "platform", platform)
    monkeypatch.setattr(
        generate_stubs.sysconfig,
        "get_config_var",
        {"Py_ENABLE_SHARED": shared, "LIBDIR": libdir}.get,
    )
    monkeypatch.delenv("LD_LIBRARY_PATH", raising=False)
    monkeypatch.delenv("DYLD_LIBRARY_PATH", raising=False)
    if existing is not None:
        monkeypatch.setenv(expected_var, existing)

    # Act
    env = generate_stubs.python_libdir_env()

    # Assert
    if expected_var is None:
        assert "LD_LIBRARY_PATH" not in env
        assert "DYLD_LIBRARY_PATH" not in env
    else:
        assert env[expected_var] == expected_value


def test_python_libdir_env_does_not_mutate_os_environ(monkeypatch: pytest.MonkeyPatch) -> None:
    """
    Test python libdir env does not mutate os environ.
    """
    # Arrange
    monkeypatch.setattr(generate_stubs.sys, "platform", "linux")
    monkeypatch.setattr(
        generate_stubs.sysconfig,
        "get_config_var",
        {"Py_ENABLE_SHARED": 1, "LIBDIR": "/uv/lib"}.get,
    )
    monkeypatch.delenv("LD_LIBRARY_PATH", raising=False)

    # Act
    env = generate_stubs.python_libdir_env()

    # Assert
    assert env["LD_LIBRARY_PATH"] == "/uv/lib"
    assert "LD_LIBRARY_PATH" not in os.environ


@pytest.mark.parametrize(
    ("profile", "profile_args"),
    [
        (None, []),
        ("nextest", ["--profile", "nextest"]),
    ],
)
def test_stub_generator_command_uses_selected_profile(
    monkeypatch: pytest.MonkeyPatch,
    profile: str | None,
    profile_args: list[str],
) -> None:
    """
    Test stub generator command uses selected profile.
    """
    if profile is None:
        monkeypatch.delenv("NAUTILUS_STUB_PROFILE", raising=False)
    else:
        monkeypatch.setenv("NAUTILUS_STUB_PROFILE", profile)

    command = generate_stubs.stub_generator_command(
        ["extension-module", "arrow", "nautilus-pyo3/mimalloc"],
    )

    assert command == [
        "cargo",
        "run",
        "--locked",
        "-p",
        "nautilus-pyo3-stubgen",
        *profile_args,
        "--features",
        "nautilus-pyo3/arrow,nautilus-pyo3/mimalloc,nautilus-pyo3/interactive-brokers-gateway",
    ]


@pytest.mark.skipif(sys.platform == "win32", reason="Creating a symlink needs privileges")
def test_format_stub_files_applies_per_file_ignores_through_a_symlink(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """
    Test per-file ignores apply to stubs formatted below a symlinked directory.
    """
    monkeypatch.setenv("PATH", str(tmp_path))
    (tmp_path / "real").mkdir()
    (tmp_path / "link").symlink_to(tmp_path / "real", target_is_directory=True)
    root = tmp_path / "link" / "nautilus_trader"
    root.mkdir()
    stub = root / "sample.pyi"
    source = "import typing\n\ndef load(value: typing.Any) -> None: ...\n"
    stub.write_text(source, encoding="utf-8")

    generate_stubs.format_stub_files(root)

    assert stub.read_text(encoding="utf-8") == source


def test_assemble_package_exports_preserves_config_alias(tmp_path: Path) -> None:
    """
    Resolve a renamed facade export from the generated binding module.
    """
    root = tmp_path / "source" / "nautilus_trader"
    generated = tmp_path / "generated" / "nautilus_trader"
    config = root / "config" / "__init__.py"
    config.parent.mkdir(parents=True)
    config.write_text(
        "from ..portfolio import PortfolioConfig as RiskPortfolioConfig\n"
        '__all__ = ["RiskPortfolioConfig"]\n',
        encoding="utf-8",
    )
    (root / "__init__.py").touch()
    (root / "portfolio").mkdir()
    (root / "portfolio" / "__init__.py").touch()
    owner = generated / "portfolio" / "__init__.pyi"
    owner.parent.mkdir(parents=True)
    owner.write_text(
        '__all__ = ["PortfolioConfig"]\n\nclass PortfolioConfig: ...\n',
        encoding="utf-8",
    )

    generate_stubs._assemble_package_exports(root, generated)

    stub = ast.parse((generated / "config" / "__init__.pyi").read_text(encoding="utf-8"))
    reexport, exports = stub.body
    assert isinstance(reexport, ast.ImportFrom)
    assert reexport.module == "nautilus_trader.portfolio"
    assert [(alias.name, alias.asname) for alias in reexport.names] == [
        ("PortfolioConfig", "RiskPortfolioConfig"),
    ]
    assert isinstance(exports, ast.Assign)
    assert ast.literal_eval(exports.value) == ["RiskPortfolioConfig"]


@pytest.mark.parametrize(
    "declaration",
    [
        '__all__ = ["MissingSymbol"]',
        'from .provider import MissingSymbol as MissingSymbol\n__all__ = ["MissingSymbol"]',
    ],
)
def test_assemble_package_exports_rejects_unresolved_declaration(
    tmp_path: Path,
    declaration: str,
) -> None:
    """
    Report the module and public name when an export cannot be resolved.
    """
    root = tmp_path / "nautilus_trader"
    facade = root / "adapters" / "example"
    facade.mkdir(parents=True)
    (root / "__init__.py").touch()
    (facade / "__init__.py").write_text(declaration, encoding="utf-8")
    (facade / "provider.py").write_text("class Present: ...", encoding="utf-8")

    with pytest.raises(
        ValueError,
        match=r"^nautilus_trader\.adapters\.example\.MissingSymbol: unresolved declared export$",
    ):
        generate_stubs._assemble_package_exports(root, tmp_path / "generated")


def test_assemble_package_exports_requires_adapter_all(tmp_path: Path) -> None:
    """
    Reject an adapter facade that omits its public export list.
    """
    root = tmp_path / "nautilus_trader"
    facade = root / "adapters" / "example"
    facade.mkdir(parents=True)
    (root / "__init__.py").touch()
    (facade / "__init__.py").touch()
    generated = tmp_path / "generated"
    stub = generated / "adapters" / "example" / "__init__.pyi"
    stub.parent.mkdir(parents=True)
    stub.write_text('__all__ = ["Internal"]\nclass Internal: ...\n', encoding="utf-8")

    with pytest.raises(
        ValueError,
        match=r"^nautilus_trader\.adapters\.example\.__all__: adapter facade must define __all__$",
    ):
        generate_stubs._assemble_package_exports(root, generated)


def test_assemble_package_exports_preserves_annotation_import(tmp_path: Path) -> None:
    """
    Retain a private import alias referenced by a public variable annotation.
    """
    root = tmp_path / "nautilus_trader"
    root.mkdir()
    (root / "__init__.py").write_text(
        "from datetime import timedelta as _timedelta\n"
        "DEFAULT_TIMEOUT: _timedelta = _timedelta(seconds=5)\n",
        encoding="utf-8",
    )
    generated = tmp_path / "generated"

    generate_stubs._assemble_package_exports(root, generated)

    tree = ast.parse((generated / "__init__.pyi").read_text(encoding="utf-8"))
    assert [ast.unparse(node) for node in tree.body] == [
        "from datetime import timedelta as _timedelta",
        "DEFAULT_TIMEOUT: _timedelta",
        "__all__ = ['DEFAULT_TIMEOUT']",
    ]


@pytest.mark.parametrize("all_target", ["__all__", "__all__: list[str]"])
def test_assemble_package_exports_preserves_wrapped_reexport(
    tmp_path: Path,
    all_target: str,
) -> None:
    """
    Match a wrapped explicit import while applying the adapter's exact export list.
    """
    root = tmp_path / "nautilus_trader"
    facade = root / "adapters" / "example"
    facade.mkdir(parents=True)
    (root / "__init__.py").touch()
    reexport = "from nautilus_trader.adapters.example.provider import (\n    Public as Public,\n)\n"
    (facade / "__init__.py").write_text(
        reexport + f'\n{all_target} = ["CONSTANT", "Public"]\n',
        encoding="utf-8",
    )
    (facade / "provider.py").write_text("def Public(): ...\n", encoding="utf-8")
    generated = tmp_path / "generated"
    stub = generated / "adapters" / "example" / "__init__.pyi"
    stub.parent.mkdir(parents=True)
    stub.write_text(
        reexport + '\n__all__ = ["CONSTANT", "Internal", "Public"]\n'
        "\nCONSTANT: str\n\nclass Internal: ...\n",
        encoding="utf-8",
    )

    generate_stubs._assemble_package_exports(root, generated)

    assert stub.read_text(encoding="utf-8") == (
        reexport + "\n__all__ = [\n    'CONSTANT',\n    'Public',\n]\n"
        "\nCONSTANT: str\n\nclass Internal: ...\n"
    )


def test_publish_stubs_preserves_handwritten_stub(tmp_path: Path) -> None:
    """
    Refuse to overwrite a handwritten file at a generated stub path.
    """
    generated = tmp_path / "generated"
    generated.mkdir()
    (generated / "__init__.pyi").write_text(generate_stubs.STUB_HEADER, encoding="utf-8")
    root = tmp_path / "nautilus_trader"
    root.mkdir()
    stub = root / "__init__.pyi"
    stub.write_text("class Handwritten: ...\n", encoding="utf-8")

    with pytest.raises(ValueError, match=r"^Cannot overwrite handwritten stub "):
        generate_stubs._publish_stubs(generated, root)

    assert stub.read_text(encoding="utf-8") == "class Handwritten: ...\n"


def test_remove_stale_top_level_adapter_stubs_deletes_generated_aliases(tmp_path: Path) -> None:
    """
    Test remove stale top level adapter stubs deletes generated aliases.
    """
    # Arrange
    root = tmp_path / "nautilus_trader"
    adapters_dir = root / "adapters"
    (adapters_dir / "polymarket").mkdir(parents=True)
    (adapters_dir / "polymarket" / "__init__.pyi").write_text(
        "class Polymarket: ...\n",
        encoding="utf-8",
    )

    stale_dir = root / "polymarket"
    stale_dir.mkdir()
    stale_init = stale_dir / "__init__.pyi"
    stale_init.write_text(generate_stubs.STUB_HEADER + "class Polymarket: ...\n", encoding="utf-8")

    (adapters_dir / "bybit").mkdir()
    (adapters_dir / "bybit" / "__init__.pyi").write_text("class Bybit: ...\n", encoding="utf-8")
    non_stale_dir = root / "bybit"
    non_stale_dir.mkdir()
    (non_stale_dir / "__init__.pyi").write_text("class Bybit: ...\n", encoding="utf-8")
    (non_stale_dir / "extra.pyi").write_text("class Extra: ...\n", encoding="utf-8")

    # Act
    generate_stubs.remove_stale_top_level_adapter_stubs(root)

    # Assert
    assert not stale_dir.exists()
    assert non_stale_dir.exists()


def test_package_exports_rejects_duplicate_names(tmp_path: Path) -> None:
    """
    Reject a facade that repeats a name in its declared export list.
    """
    root = tmp_path / "nautilus_trader"
    root.mkdir()
    (root / "__init__.py").write_text("__all__ = ['A', 'A']\n", encoding="utf-8")

    with pytest.raises(ValueError, match=r"nautilus_trader\.__all__ must not contain duplicates"):
        generate_stubs._assemble_package_exports(root, tmp_path / "generated")


def test_generated_stubs_do_not_expose_top_level_adapter_packages() -> None:
    """
    Test generated stubs do not expose top level adapter packages.
    """
    # Arrange
    adapters_dir = STUB_ROOT / "adapters"

    # Act
    adapter_names = sorted(path.parent.name for path in adapters_dir.glob("*/__init__.pyi"))
    exposed = [
        adapter_name
        for adapter_name in adapter_names
        if (STUB_ROOT / adapter_name / "__init__.pyi").exists()
    ]

    # Assert
    assert not exposed


def test_binance_stub_exposes_python_migration_surface() -> None:
    """
    Test binance stub exposes python migration surface.
    """
    stub = (STUB_ROOT / "adapters" / "binance" / "__init__.pyi").read_text(encoding="utf-8")
    stub_module = ast.parse(stub)
    exported = next(
        ast.literal_eval(node.value)
        for node in stub_module.body
        if isinstance(node, ast.Assign)
        and any(isinstance(target, ast.Name) and target.id == "__all__" for target in node.targets)
    )

    expected = {
        "BINANCE",
        "BINANCE_CLIENT_ID",
        "BINANCE_VENUE",
        "decode_binance_futures_client_order_id",
        "decode_binance_spot_client_order_id",
        "load_binance_instruments",
        "load_binance_order_book_deltas",
    }

    functions = {node.name: node for node in stub_module.body if isinstance(node, ast.FunctionDef)}
    reexports = {
        (node.module, alias.name, alias.asname)
        for node in stub_module.body
        if isinstance(node, ast.ImportFrom)
        for alias in node.names
    }
    imports = {
        (alias.name, alias.asname)
        for node in stub_module.body
        if isinstance(node, ast.Import)
        for alias in node.names
    }

    assert expected <= set(exported)
    assert "BinanceOrderBookDeltaDataLoader" not in exported
    assert "BINANCE: str" in stub
    assert "BINANCE_CLIENT_ID: model.ClientId" in stub
    assert "BINANCE_VENUE: model.Venue" in stub
    assert (
        "nautilus_trader.adapters.binance.instruments",
        "load_binance_instruments",
        "load_binance_instruments",
    ) in reexports
    load = functions["load_binance_order_book_deltas"]
    assert load.decorator_list == []
    assert [argument.arg for argument in load.args.args] == ["file_path", "nrows"]
    assert ast.unparse(load.args.args[0].annotation) == "str | os.PathLike | pathlib.Path"
    assert ast.unparse(load.args.args[1].annotation) == "int | None"
    assert [ast.unparse(default) for default in load.args.defaults] == ["None"]
    assert ("pandas", "pd") in imports
    assert ast.unparse(load.returns) == "pd.DataFrame"
    assert len(load.body) == 1
    assert isinstance(load.body[0], ast.Expr)
    assert isinstance(load.body[0].value, ast.Constant)
    assert load.body[0].value.value is Ellipsis

    for name in (
        "decode_binance_futures_client_order_id",
        "decode_binance_spot_client_order_id",
    ):
        function = functions[name]
        assert [argument.arg for argument in function.args.args] == ["encoded"]
        assert ast.unparse(function.args.args[0].annotation) == "str"
        assert ast.unparse(function.returns) == "str"
        assert len(function.body) == 1
        assert isinstance(function.body[0], ast.Expr)
        assert isinstance(function.body[0].value, ast.Constant)
        assert function.body[0].value.value is Ellipsis


STUB_ROOT = WORKSPACE_ROOT / "python" / "nautilus_trader"

STUB_ENUM_CLASS_RE = re.compile(r"^class\s+(\w+)\s*\(\s*(?:enum\.)?Enum\s*\)\s*:")
STUB_VARIANT_RE = re.compile(r"^\s+([A-Za-z_]\w*)\s*=\s*\.\.\.")
RUST_CONFIG_STRUCT_RE = re.compile(
    r"^\s*pub\s+struct\s+([A-Za-z_]\w*Config)\b",
    re.MULTILINE,
)
RUST_CONFIG_IMPL_RE = re.compile(
    r"^\s*impl\s+([A-Za-z_]\w*Config)\s*\{",
    re.MULTILINE,
)
RUST_CONFIG_GETTER_MACRO_RE = re.compile(
    r"impl_pyo3_config_getters!\(\s*([A-Za-z_]\w*Config)\s*\{",
)
RUST_CONFIG_MACRO_INVOCATION_RE = re.compile(
    r"^\s*([A-Za-z_]\w*)!\(\s*([A-Za-z_]\w*Config)\s*\);\s*$",
    re.MULTILINE,
)
RUST_MACRO_RE = re.compile(r"^\s*macro_rules!\s+([A-Za-z_]\w*)\s*\{", re.MULTILINE)
RUST_STRUCT_FIELD_RE = re.compile(
    r"^\s*(?:pub(?:\([^)]*\))?\s+)?([A-Za-z_]\w*)\s*:",
    re.MULTILINE,
)
RUST_FUNCTION_RE = re.compile(
    r"\b(?:pub(?:\([^)]*\))?\s+)?(?:const\s+)?fn\s+([A-Za-z_]\w*)\s*(?:<[^>{}]+>)?\s*\(",
)
PYO3_SIGNATURE_RE = re.compile(r"#\[pyo3\(signature\s*=\s*\((.*?)\)\)\]", re.DOTALL)

CONFIG_READBACK_REPLACEMENTS = {
    (
        "nautilus_trader.persistence",
        "DataCatalogConfig",
        "fs_rust_storage_options",
    ): "fs_rust_storage_option_keys",
}

WRITABLE_CONFIG_PROPERTIES = {
    ("nautilus_trader.common", "DataActorConfig"): {
        "actor_id",
        "log_commands",
        "log_events",
    },
    ("nautilus_trader.adapters.interactive_brokers", "InteractiveBrokersDataClientConfig"): {
        "instrument_provider",
    },
    ("nautilus_trader.adapters.interactive_brokers", "InteractiveBrokersExecutionClientConfig"): {
        "instrument_provider",
    },
    (
        "nautilus_trader.adapters.interactive_brokers",
        "InteractiveBrokersInstrumentProviderConfig",
    ): {"cache_path"},
}

PUBLIC_MEMBER_AFFIX_ALLOWLIST = check_pyo3_names.PUBLIC_SUFFIX_NAMES

# Generated stubs intentionally omit every public property on these wire-schema,
# acknowledgement, and error DTOs. They are confirmed non-contract runtime members
# under the plan property-audit "adapter wire-schema DTOs" classification, so the
# bidirectional guard does not require stub coverage for them. Reduce this set only
# after the owning crate exposes a member as part of the supported public contract.
NON_CONTRACT_DTO_CLASSES = frozenset(
    {
        ("nautilus_trader.adapters.bybit", "BybitAccountDetails"),
        ("nautilus_trader.adapters.bybit", "BybitFeeRate"),
        ("nautilus_trader.adapters.bybit", "BybitNativeTpSlParams"),
        ("nautilus_trader.adapters.bybit", "BybitOrder"),
        ("nautilus_trader.adapters.bybit", "BybitOrderCursorList"),
        ("nautilus_trader.adapters.bybit", "BybitServerTime"),
        ("nautilus_trader.adapters.bybit", "BybitTickerData"),
        ("nautilus_trader.adapters.bybit", "BybitTickersParams"),
        ("nautilus_trader.adapters.databento", "DatabentoSubscriptionAck"),
    },
)

# Runtime methods absent from generated stubs due to pyo3_stub_gen trait bound
# limits on complex tuple parameter types. The bidirectional guard surfaces each
# as a real contract gap; they remain deferred until the generator supports those
# types. Do not add entries here without a concrete deferral reason.
DEFERRED_RUNTIME_METHODS = frozenset(
    {
        ("nautilus_trader.adapters.kraken", "KrakenFuturesHttpClient", "edit_orders_batch"),
        ("nautilus_trader.adapters.kraken", "KrakenFuturesHttpClient", "submit_orders_batch"),
        ("nautilus_trader.adapters.kraken", "KrakenSpotHttpClient", "submit_orders_batch"),
    },
)

ADAPTER_CONFIG_SECRET_FIELDS = {
    "api_key",
    "api_key_id",
    "api_secret",
    "api_passphrase",
    "app_key",
    "builder_api_key",
    "builder_api_secret",
    "builder_passphrase",
    "http_rpc_url",
    "password",
    "passphrase",
    "private_key",
    "session_key",
    "tardis_http_url",
    "tardis_ws_url",
    "wss_rpc_url",
}

ADAPTER_CONFIG_READBACK_REPLACEMENTS = {
    "proxy_url": "has_proxy_url",
    "submitter_proxy_urls": "has_submitter_proxy_urls",
    "canceller_proxy_urls": "has_canceller_proxy_urls",
}

ADAPTER_CONFIG_FIELD_READBACK_REPLACEMENTS = {
    (
        "nautilus_trader.adapters.blockchain",
        "BlockchainDataClientConfig",
        "postgres_cache_database_config",
    ): "has_postgres_cache_database_config",
    (
        "nautilus_trader.adapters.blockchain",
        "BlockchainExecutionClientConfig",
        "postgres_cache_database_config",
    ): "has_postgres_cache_database_config",
    (
        "nautilus_trader.adapters.interactive_brokers",
        "DockerizedIBGatewayConfig",
        "password",
    ): "has_password",
}

ADAPTER_CONFIG_CONSTRUCTOR_ONLY_FIELDS = {
    (
        "nautilus_trader.adapters.interactive_brokers",
        "InteractiveBrokersDataClientConfig",
        "dockerized_gateway",
    ),
    (
        "nautilus_trader.adapters.interactive_brokers",
        "InteractiveBrokersExecutionClientConfig",
        "dockerized_gateway",
    ),
    (
        "nautilus_trader.adapters.kalshi",
        "KalshiDataClientConfig",
        "base_url_http",
    ),
    (
        "nautilus_trader.adapters.kalshi",
        "KalshiDataClientConfig",
        "base_url_http_read",
    ),
    (
        "nautilus_trader.adapters.kalshi",
        "KalshiDataClientConfig",
        "base_url_ws",
    ),
    (
        "nautilus_trader.adapters.kalshi",
        "KalshiExecutionClientConfig",
        "base_url_http",
    ),
    (
        "nautilus_trader.adapters.kalshi",
        "KalshiExecutionClientConfig",
        "base_url_http_read",
    ),
    (
        "nautilus_trader.adapters.kalshi",
        "KalshiExecutionClientConfig",
        "base_url_ws",
    ),
}


def _parse_stub_enum_variants(stub_root: Path) -> dict[str, list[str]]:
    """
    Parse all .pyi files and return enum_name -> list of variant names.
    """
    result: dict[str, list[str]] = {}

    for pyi in sorted(stub_root.rglob("*.pyi")):
        current_enum: str | None = None

        for line in pyi.read_text(encoding="utf-8").splitlines():
            class_match = STUB_ENUM_CLASS_RE.match(line)
            if class_match:
                current_enum = class_match.group(1)
                result.setdefault(current_enum, [])
                continue

            if current_enum is not None:
                variant_match = STUB_VARIANT_RE.match(line)
                if variant_match:
                    result[current_enum].append(variant_match.group(1))
                elif line.strip() and not line[0].isspace():
                    current_enum = None

    return result


def test_live_stub_exposes_native_live_node_config_signature() -> None:
    """
    Test live stub exposes native live node config signature.
    """
    live_stub = (STUB_ROOT / "live" / "__init__.pyi").read_text(encoding="utf-8")

    assert "@typing.final\nclass LiveNodeConfig:" in live_stub
    assert "@typing.final\nclass QueueMonitorConfig:" in live_stub
    assert re.search(
        r"portfolio:\s+(?:portfolio\.)?PortfolioConfig \| None = None",
        live_stub,
    )
    assert re.search(
        r"queue_monitor:\s+QueueMonitorConfig \| None = None",
        live_stub,
    )
    assert '"PortfolioConfig"' in live_stub


def test_live_stub_exposes_run_async_coroutine_signature() -> None:
    """
    Test live stub exposes run async coroutine signature.
    """
    live_stub = (STUB_ROOT / "live" / "__init__.pyi").read_text(encoding="utf-8")

    assert (
        "def run_async(self) -> collections.abc.Coroutine[typing.Any, typing.Any, None]: ..."
        in live_stub
    )


def test_live_stub_exposes_builder_engine_config_methods() -> None:
    """
    Test live stub exposes builder engine config methods.
    """
    live_stub = (STUB_ROOT / "live" / "__init__.pyi").read_text(encoding="utf-8")

    assert (
        "def with_cache_config(self, config: common.CacheConfig) -> LiveNodeBuilder: ..."
        in live_stub
    )
    assert (
        "def with_msgbus_config(self, config: common.MessageBusConfig) -> LiveNodeBuilder: ..."
        in live_stub
    )
    assert (
        "def with_external_msgbus_factory(self, factory: typing.Any) -> LiveNodeBuilder: ..."
        in live_stub
    )
    assert (
        "def with_portfolio_config(self, config: portfolio.PortfolioConfig) -> LiveNodeBuilder: ..."
        in live_stub
    )
    assert (
        "def with_data_engine_config(self, config: LiveDataEngineConfig) -> LiveNodeBuilder: ..."
        in live_stub
    )
    assert (
        "def with_risk_engine_config(self, config: LiveRiskEngineConfig) -> LiveNodeBuilder: ..."
        in live_stub
    )
    assert (
        "def with_exec_engine_config(self, config: LiveExecutionEngineConfig) -> LiveNodeBuilder: ..."
        in live_stub
    )


@pytest.mark.parametrize(
    ("module_name", "class_name"),
    [
        ("nautilus_trader.adapters.dydx", "DydxClientOrderIdEncoder"),
        ("nautilus_trader.infrastructure", "RedisCacheConfig"),
        ("nautilus_trader.infrastructure", "RedisMessageBusConfig"),
        ("nautilus_trader.infrastructure", "RedisMessageBusFactory"),
        ("nautilus_trader.persistence", "ParquetDataCatalog"),
        ("nautilus_trader.persistence", "StreamingFeatherWriter"),
    ],
)
def test_stub_constructor_matches_runtime(module_name: object, class_name: object) -> None:
    """
    Test stub constructor matches runtime.
    """
    runtime_class = getattr(importlib.import_module(module_name), class_name)
    stub_path = STUB_ROOT.joinpath(*module_name.split(".")[1:], "__init__.pyi")
    stub_module = ast.parse(stub_path.read_text(encoding="utf-8"))
    stub_class = next(
        node
        for node in stub_module.body
        if isinstance(node, ast.ClassDef) and node.name == class_name
    )
    methods = {node.name: node for node in stub_class.body if isinstance(node, ast.FunctionDef)}

    assert "__init__" not in methods
    assert "new" not in methods
    assert "new_session" not in methods

    constructor = methods["__new__"]
    assert constructor.args.args[0].arg == "cls"
    assert ast.unparse(constructor.returns) == class_name
    stub_parameters = [argument.arg for argument in constructor.args.args[1:]]
    runtime_signature = inspect.signature(runtime_class)
    runtime_parameters = list(runtime_signature.parameters)
    stub_default_parameters = (
        stub_parameters[-len(constructor.args.defaults) :] if constructor.args.defaults else []
    )
    stub_defaults = {
        name: ast.literal_eval(default)
        for name, default in zip(
            stub_default_parameters,
            constructor.args.defaults,
            strict=True,
        )
    }
    runtime_default_parameters = [
        name
        for name, parameter in runtime_signature.parameters.items()
        if parameter.default is not inspect.Parameter.empty
    ]
    runtime_defaults = {
        name: runtime_signature.parameters[name].default for name in runtime_default_parameters
    }

    assert stub_parameters == runtime_parameters
    assert stub_default_parameters == runtime_default_parameters
    assert stub_defaults == runtime_defaults


def test_stub_members_match_runtime_names() -> None:  # noqa: C901
    """
    Test stub members match runtime names.
    """
    forward_missing = []
    reverse_missing = []
    kind_mismatches = []
    affixed_names = set()
    runtime_name_mismatches = []

    for stub_path in sorted(STUB_ROOT.rglob("__init__.pyi")):
        relative_package = stub_path.relative_to(STUB_ROOT).parent
        if any(part.startswith("_") for part in relative_package.parts):
            continue

        module_name = _module_name_from_stub_path(relative_package)
        module = importlib.import_module(module_name)
        stub_module = ast.parse(stub_path.read_text(encoding="utf-8"))
        runtime_names = set(dir(module))
        stub_names = {
            node.name
            for node in stub_module.body
            if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef))
        }
        forward_missing.extend(
            f"{module_name}.{name}"
            for name in sorted(_stub_names_missing_at_runtime(stub_names, runtime_names))
        )
        affixed_names.update(
            f"{module_name}.{name}" for name in runtime_names | stub_names if _has_rust_affix(name)
        )

        for name in stub_names:
            if name not in runtime_names:
                continue
            runtime_name = getattr(getattr(module, name), "__name__", name)
            if runtime_name != name or _has_rust_affix(runtime_name):
                runtime_name_mismatches.append(f"{module_name}.{name} -> {runtime_name}")

        for stub_class in (node for node in stub_module.body if isinstance(node, ast.ClassDef)):
            if _has_rust_affix(stub_class.name):
                affixed_names.add(f"{module_name}.{stub_class.name}")
            runtime_class = getattr(module, stub_class.name, None)
            if not isinstance(runtime_class, type):
                forward_missing.append(f"{module_name}.{stub_class.name}")
                continue

            if runtime_class.__name__ != stub_class.name:
                runtime_name_mismatches.append(
                    f"{module_name}.{stub_class.name} -> {runtime_class.__name__}",
                )

            class_key = (module_name, stub_class.name)
            runtime_names = set(dir(runtime_class))
            stub_kinds = _stub_member_kinds(stub_class.body, class_scope=True)
            stub_names = set(stub_kinds)
            forward_missing.extend(
                f"{module_name}.{stub_class.name}.{name}"
                for name in sorted(_stub_names_missing_at_runtime(stub_names, runtime_names))
            )
            affixed_names.update(
                f"{module_name}.{stub_class.name}.{name}"
                for name in runtime_names | stub_names
                if _has_rust_affix(name, PUBLIC_MEMBER_AFFIX_ALLOWLIST)
            )

            for name, obj in runtime_class.__dict__.items():
                if name.startswith("_") or not callable(obj):
                    continue
                runtime_name = getattr(obj, "__name__", name)
                if runtime_name != name or _has_rust_affix(
                    runtime_name,
                    PUBLIC_MEMBER_AFFIX_ALLOWLIST,
                ):
                    runtime_name_mismatches.append(
                        f"{module_name}.{stub_class.name}.{name} -> {runtime_name}",
                    )
            _collect_reverse_member_drift(
                class_key,
                runtime_class,
                stub_kinds,
                reverse_missing,
                kind_mismatches,
            )

    assert not forward_missing, (
        "Stub members missing at runtime; register intended public APIs or remove stale stub "
        "metadata:\n" + "\n".join(forward_missing)
    )
    assert not reverse_missing, (
        "Runtime members missing from stubs; add the binding at the PyO3 source and regenerate, "
        "or register confirmed non-contract members in NON_CONTRACT_DTO_CLASSES:\n"
        + "\n".join(reverse_missing)
    )
    assert not kind_mismatches, (
        "Stub and runtime members differ in property-versus-method kind:\n"
        + "\n".join(
            kind_mismatches,
        )
    )
    assert not affixed_names, "Rust affixes exposed at runtime or in stubs:\n" + "\n".join(
        sorted(affixed_names),
    )
    assert not runtime_name_mismatches, "Runtime __name__ values differ from public names:\n" + (
        "\n".join(runtime_name_mismatches)
    )


def _has_rust_affix(name: object, allowed_names: object = frozenset()) -> object:
    return name not in allowed_names and (
        name.startswith("py_")
        or name.endswith("_py")
        or (name.startswith("Py") and len(name) > 2 and name[2].isupper())
    )


def _stub_names_missing_at_runtime(stub_names: object, runtime_names: object) -> object:
    return {
        name
        for name in stub_names
        if name not in runtime_names
        and not (name.endswith("_") and keyword.iskeyword(name[:-1]) and name[:-1] in runtime_names)
    }


def _stub_function_kind(fn: object) -> str:
    for decorator in fn.decorator_list:
        if isinstance(decorator, ast.Name) and decorator.id == "property":
            return "property"

        if isinstance(decorator, ast.Attribute):
            if decorator.attr == "property":
                return "property"

            if decorator.attr in {"setter", "deleter"}:
                return "accessor"
    return "method"


def _stub_member_kinds(stub_body: object, class_scope: object) -> object:
    kinds: dict[str, str] = {}

    for node in stub_body:
        if not isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)):
            continue

        if class_scope:
            if node.name.startswith("__") and node.name not in {"__init__", "__new__"}:
                continue
        elif node.name.startswith("__"):
            continue
        kind = _stub_function_kind(node)
        if kind == "property":
            kinds[node.name] = "property"
        elif kind == "method" and kinds.get(node.name) != "property":
            kinds[node.name] = "method"
    return kinds


def _runtime_member_kind(runtime_class: object, name: object) -> str | None:
    obj = inspect.getattr_static(runtime_class, name, None)
    if obj is None:
        return None
    type_name = type(obj).__name__
    if isinstance(obj, property) or type_name == "getset_descriptor":
        return "property"

    if type_name in {
        "method_descriptor",
        "classmethod_descriptor",
        "staticmethod_descriptor",
        "function",
        "builtin_function_or_method",
        "method",
    }:
        return "method"

    if inspect.isfunction(obj) or inspect.ismethod(obj) or inspect.ismethoddescriptor(obj):
        return "method"
    return None


def _keyword_alias(name: object) -> str | None:
    return f"{name}_" if keyword.iskeyword(name) else None


def _collect_reverse_member_drift(
    class_key: object,
    runtime_class: object,
    stub_kinds: object,
    reverse_missing: object,
    kind_mismatches: object,
) -> None:
    module_name, class_name = class_key
    non_contract_dto = class_key in NON_CONTRACT_DTO_CLASSES

    for name in runtime_class.__dict__:
        if name.startswith("_"):
            continue
        runtime_kind = _runtime_member_kind(runtime_class, name)
        if runtime_kind is None:
            continue
        alias = _keyword_alias(name)
        stub_name = alias if alias is not None and alias in stub_kinds else name
        if stub_name in stub_kinds:
            stub_kind = stub_kinds[stub_name]
            if stub_kind != runtime_kind:
                kind_mismatches.append(
                    f"{module_name}.{class_name}.{name}: runtime {runtime_kind} vs stub {stub_kind}",
                )
            continue

        if runtime_kind == "property" and non_contract_dto:
            continue

        if runtime_kind == "method" and (module_name, class_name, name) in DEFERRED_RUNTIME_METHODS:
            continue
        reverse_missing.append(f"{module_name}.{class_name}.{name} ({runtime_kind})")


def test_collect_reverse_member_drift_reports_gaps_and_respects_allowlists(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """
    Test collect reverse member drift reports gaps and respects allowlists.
    """

    class Runtime:
        """
        Collect runtime tests.
        """

        @property
        def matched_prop(self) -> int:
            """
            Matched prop.
            """
            return 1

        def matched_method(self) -> None:
            """
            Return the matched method.
            """

        @property
        def drifted_to_method(self) -> int:
            """
            Drifted to method.
            """
            return 1

        @property
        def allowlisted_prop(self) -> int:
            """
            Allowlisted prop.
            """
            return 1

        def deferred_method(self) -> None:
            """
            Deferred method.
            """

        def unreported_gap(self) -> None:
            """
            Unreported gap.
            """

    stub = ast.parse(
        "class Runtime:\n"
        "    @property\n    def matched_prop(self) -> int: ...\n"
        "    def matched_method(self) -> None: ...\n"
        "    def drifted_to_method(self) -> None: ...\n",
    ).body[0]
    stub_kinds = _stub_member_kinds(stub.body, class_scope=True)

    key = ("ns", "Runtime")
    module = sys.modules[__name__]
    monkeypatch.setattr(module, "NON_CONTRACT_DTO_CLASSES", frozenset({key}))
    monkeypatch.setattr(module, "DEFERRED_RUNTIME_METHODS", frozenset({(*key, "deferred_method")}))

    reverse_missing = []
    kind_mismatches = []
    _collect_reverse_member_drift(key, Runtime, stub_kinds, reverse_missing, kind_mismatches)

    assert reverse_missing == ["ns.Runtime.unreported_gap (method)"]
    assert kind_mismatches == [
        "ns.Runtime.drifted_to_method: runtime property vs stub method",
    ]


def test_collect_reverse_member_drift_resolves_keyword_alias() -> None:
    """
    Test collect reverse member drift resolves keyword alias.
    """

    class TransactionLike:
        """
        Collect transaction like tests.
        """

    setattr(TransactionLike, "from", property(lambda self: "x"))

    stub = ast.parse(
        "class TransactionLike:\n    @property\n    def from_(self) -> str: ...\n",
    ).body[0]
    stub_kinds = _stub_member_kinds(stub.body, class_scope=True)

    reverse_missing = []
    kind_mismatches = []
    _collect_reverse_member_drift(
        ("ns", "TransactionLike"),
        TransactionLike,
        stub_kinds,
        reverse_missing,
        kind_mismatches,
    )

    assert reverse_missing == []
    assert kind_mismatches == []


def test_pylist_construction_propagates_pyresult_collections() -> None:
    """
    Test pylist construction propagates pyresult collections.
    """
    violations = []
    list_pattern = re.compile(r"PyList::new\(py,\s*(\w+)(\?)?\)")

    for rust_path in sorted((WORKSPACE_ROOT / "crates").rglob("*.rs")):
        lines = rust_path.read_text(encoding="utf-8").splitlines()
        for index, line in enumerate(lines):
            match = list_pattern.search(line)
            if match is None or match.group(2) is not None:
                continue

            binding = re.escape(match.group(1))
            preceding_lines = "\n".join(lines[max(0, index - 12) : index])
            if re.search(rf"let\s+{binding}\s*:\s*PyResult<Vec<_>>", preceding_lines):
                relative_path = rust_path.relative_to(WORKSPACE_ROOT)
                violations.append(f"{relative_path}:{index + 1}")

    assert not violations, "PyResult collections passed to PyList without `?`:\n" + "\n".join(
        violations,
    )


def test_stub_signatures_match_runtime() -> None:
    """
    Compare generated signatures with inspectable runtime callables.
    """
    mismatches = []

    for stub_path in sorted(STUB_ROOT.rglob("__init__.pyi")):
        relative_package = stub_path.relative_to(STUB_ROOT).parent
        if any(part.startswith("_") for part in relative_package.parts):
            continue

        module_name = _module_name_from_stub_path(relative_package)
        module = importlib.import_module(module_name)
        stub_module = ast.parse(stub_path.read_text(encoding="utf-8"))

        mismatches.extend(_signature_mismatches(module_name, stub_module, module))
        for stub_class in (node for node in stub_module.body if isinstance(node, ast.ClassDef)):
            runtime_class = getattr(module, stub_class.name, None)
            if isinstance(runtime_class, type):
                mismatches.extend(
                    _signature_mismatches(
                        f"{module_name}.{stub_class.name}",
                        stub_class,
                        runtime_class,
                    ),
                )

    assert mismatches == []


@pytest.mark.parametrize(
    ("module", "class_name", "callable_name", "parameter", "expected"),
    [
        ("common", "Logger", "__new__", "name", "'Python'"),
        ("common", "DataActor", "subscribe_signal", "name", "''"),
        ("core", None, "unix_nanos_to_iso8601", "nanos_precision", "True"),
        ("adapters.okx", None, "get_okx_http_base_url", "region", "None"),
        ("adapters.okx", None, "get_okx_ws_url_business", "region", "None"),
        ("adapters.okx", None, "get_okx_ws_url_private", "region", "None"),
        ("adapters.okx", None, "get_okx_ws_url_public", "region", "None"),
        ("backtest", "BacktestEngine", "add_venue", "book_type", "model.BookType.L1_MBP"),
        ("model", "BarType", "__new__", "aggregation_source", "AggregationSource.EXTERNAL"),
        ("risk", "FixedRiskSizer", "calculate", "commission_rate", "decimal.Decimal(0)"),
        ("risk", "FixedRiskSizer", "calculate", "exchange_rate", "decimal.Decimal(1)"),
        ("trading", "DeltaNeutralVolConfig", "__new__", "target_put_delta", "-0.2"),
        (
            "trading",
            "StrategyConfig",
            "__new__",
            "market_exit_time_in_force",
            "model.TimeInForce.GTC",
        ),
        ("live", "LiveExecutionEngineConfig", "__new__", "open_check_lookback_mins", "60"),
        ("live", "_ClientRuntime", "__new__", "capacity", "1024"),
        ("persistence", "RotationConfig", "scheduled_dates", "timezone", "'UTC'"),
    ],
)
def test_stub_preserves_concrete_defaults(
    module: str,
    class_name: str | None,
    callable_name: str,
    parameter: str,
    expected: str,
) -> None:
    """
    Preserve literals and Python-qualified values from binding defaults.
    """
    stub = _read_stub(*module.split("."))
    owner = _stub_class(stub, class_name) if class_name is not None else stub
    (function,) = _stub_methods_by_name(owner)[callable_name]
    _, default = _stub_parameters(function.args)[parameter]

    assert default is not None
    assert ast.unparse(default) == expected


@pytest.mark.parametrize(
    ("adapter", "class_name", "callable_name", "parameter", "annotation"),
    [
        ("deribit", "DeribitHttpClient", "__new__", "environment", "DeribitEnvironment"),
        ("dydx", "DydxHttpClient", "__new__", "network", "DydxNetwork"),
        (
            "hyperliquid",
            "HyperliquidHttpClient",
            "__new__",
            "environment",
            "HyperliquidEnvironment",
        ),
        (
            "hyperliquid",
            "HyperliquidHttpClient",
            "from_credentials",
            "environment",
            "HyperliquidEnvironment",
        ),
        (
            "hyperliquid",
            "HyperliquidHttpClient",
            "from_env",
            "environment",
            "HyperliquidEnvironment",
        ),
        ("okx", "OKXHttpClient", "__new__", "environment", "OKXEnvironment"),
    ],
)
def test_stub_elides_forward_local_defaults(
    adapter: str,
    class_name: str,
    callable_name: str,
    parameter: str,
    annotation: str,
) -> None:
    """
    Preserve optionality when the enum definition follows the class using it.
    """
    stub = _read_stub("adapters", adapter)
    cls = _stub_class(stub, class_name)
    enum = _stub_class(stub, annotation)
    (function,) = _stub_methods_by_name(cls)[callable_name]
    _, default = _stub_parameters(function.args)[parameter]

    assert cls.lineno < enum.lineno
    assert isinstance(default, ast.Constant)
    assert default.value is Ellipsis


def test_stub_preserves_required_nullable_parameter() -> None:
    """
    Keep venue required even though the constructor accepts None.
    """
    from nautilus_trader.common import SocketStateChanged

    stub = _stub_class(_read_stub("common"), "SocketStateChanged")
    (constructor,) = _stub_methods_by_name(stub)["__new__"]
    venue = next(arg for arg in constructor.args.args if arg.arg == "venue")

    assert ast.unparse(venue.annotation) == "model.Venue | None"
    assert _stub_parameters(constructor.args)["venue"] == (
        inspect.Parameter.POSITIONAL_OR_KEYWORD,
        None,
    )
    assert (
        inspect.signature(SocketStateChanged).parameters["venue"].default is inspect.Parameter.empty
    )


def test_generated_account_id_stub_matches_runtime() -> None:
    """
    Match the macro-generated identifier declarations to the runtime.
    """
    from nautilus_trader.model import AccountId

    stub_class = _stub_class(_read_stub("model"), "AccountId")
    methods = _stub_methods_by_name(stub_class)
    (constructor,) = methods["__new__"]
    (value,) = methods["value"]
    (from_str,) = methods["from_str"]
    assert methods.keys().isdisjoint(
        {"__init__", "__richcmp__", "_safe_constructor", "safe_constructor"},
    )
    assert _signature_mismatches("nautilus_trader.model.AccountId", stub_class, AccountId) == []
    assert _stub_function_kind(value) == "property"
    assert [ast.unparse(decorator) for decorator in from_str.decorator_list] == ["staticmethod"]
    for method in (constructor, from_str):
        parameter = method.args.args[-1]
        assert parameter.annotation is not None
        assert ast.unparse(parameter.annotation) == "str"
        assert method.returns is not None
        assert ast.unparse(method.returns) == "AccountId"
    assert value.returns is not None
    assert ast.unparse(value.returns) == "str"

    account_id = AccountId(value="SIM-001")
    assert account_id.value == "SIM-001"
    assert AccountId.from_str(value="SIM-001") == account_id
    assert account_id.__reduce__() == (AccountId._safe_constructor, (), ("SIM-001",))
    with pytest.raises(AttributeError):
        account_id.value = "SIM-002"


@pytest.mark.parametrize(
    ("class_name", "value", "constructor_types", "properties"),
    [
        (
            "InstrumentId",
            "ETH.DERIBIT",
            ["Symbol", "Venue"],
            {"symbol": "Symbol", "venue": "Venue", "value": "str"},
        ),
        (
            "OptionSeriesId",
            "DERIBIT:ETH:USDC:2023-11-14T22:13:20Z",
            ["str", "str", "str", "int", "InstrumentId | None"],
            {
                "venue": "Venue",
                "underlying": "str",
                "underlying_instrument_id": "InstrumentId",
                "settlement_currency": "str",
                "expiration_ns": "int",
                "value": "str",
            },
        ),
        (
            "Symbol",
            "ETH.PERP",
            ["str"],
            {"value": "str", "is_composite": "bool", "root": "str", "topic": "str"},
        ),
        ("TradeId", "T-123456", ["str"], {"value": "str"}),
    ],
)
def test_handwritten_identifier_stubs_match_runtime(
    class_name: str,
    value: str,
    constructor_types: list[str],
    properties: dict[str, str],
) -> None:
    """
    Match identifier constructors, factories, and read-only properties to the runtime.
    """
    model = importlib.import_module("nautilus_trader.model")
    runtime_class = getattr(model, class_name)
    stub_class = _stub_class(_read_stub("model"), class_name)
    methods = _stub_methods_by_name(stub_class)
    (constructor,) = methods["__new__"]
    (from_str,) = methods["from_str"]

    assert methods.keys().isdisjoint(
        {"__init__", "__richcmp__", "_safe_constructor", "safe_constructor"},
    )
    mismatches = _signature_mismatches(
        f"nautilus_trader.model.{class_name}",
        stub_class,
        runtime_class,
    )
    assert mismatches == []
    assert [ast.unparse(arg.annotation) for arg in constructor.args.args[1:]] == constructor_types
    assert ast.unparse(constructor.returns) == class_name
    assert ast.unparse(from_str.args.args[0].annotation) == "str"
    assert ast.unparse(from_str.returns) == class_name
    assert [ast.unparse(decorator) for decorator in from_str.decorator_list] == ["staticmethod"]

    instance = runtime_class.from_str(value=value)

    for name, annotation in properties.items():
        (getter,) = methods[name]
        assert _stub_function_kind(getter) == "property"
        assert ast.unparse(getter.returns) == annotation
        with pytest.raises(AttributeError):
            setattr(instance, name, getattr(instance, name))


def test_option_series_stub_preserves_reference_defaults() -> None:
    """
    Preserve the optional reference instrument on both construction paths.
    """
    stub_class = _stub_class(_read_stub("model"), "OptionSeriesId")
    methods = _stub_methods_by_name(stub_class)
    (constructor,) = methods["__new__"]
    (from_expiry,) = methods["from_expiry"]

    assert [ast.unparse(decorator) for decorator in from_expiry.decorator_list] == ["staticmethod"]
    assert [ast.unparse(arg.annotation) for arg in from_expiry.args.args] == [
        "str",
        "str",
        "str",
        "str",
        "InstrumentId | None",
    ]
    assert ast.unparse(from_expiry.returns) == "OptionSeriesId"
    for method in (constructor, from_expiry):
        assert method.args.args[-1].arg == "underlying_instrument_id"
        (default,) = method.args.defaults
        assert isinstance(default, ast.Constant)
        assert default.value is None


@pytest.mark.parametrize(
    ("class_name", "constructor_types", "parameter_name", "expected_default"),
    [
        ("FixedTickScheme", ["str", "int", "Price | None"], "increment", None),
        (
            "TieredTickScheme",
            ["str", "typing.Sequence[tuple[float, float, float]]", "int", "int"],
            "max_ticks_per_tier",
            100,
        ),
    ],
)
def test_tick_scheme_stub_defaults_match_runtime(
    class_name: str,
    constructor_types: list[str],
    parameter_name: str,
    expected_default: int | None,
) -> None:
    """
    Preserve concrete constructor and price method defaults in the stub.
    """
    model = importlib.import_module("nautilus_trader.model")
    runtime_class = getattr(model, class_name)
    methods = _stub_methods_by_name(_stub_class(_read_stub("model"), class_name))
    (constructor,) = methods["__new__"]
    (default,) = constructor.args.defaults

    assert "__init__" not in methods
    assert [ast.unparse(arg.annotation) for arg in constructor.args.args[1:]] == constructor_types
    assert ast.unparse(constructor.returns) == class_name
    assert constructor.args.args[-1].arg == parameter_name
    assert ast.literal_eval(default) == expected_default
    assert inspect.signature(runtime_class).parameters[parameter_name].default == expected_default

    for name in ("next_bid_price", "next_ask_price"):
        (method,) = methods[name]
        (default,) = method.args.defaults
        assert method.args.args[-1].arg == "n"
        assert ast.literal_eval(default) == 0
        assert inspect.signature(getattr(runtime_class, name)).parameters["n"].default == 0


@pytest.mark.parametrize("method_name", ["next_bid_price", "next_ask_price"])
@pytest.mark.parametrize("remove_keyword_only", [False, True])
def test_significant_figures_price_parameter_kinds(
    method_name: str,
    remove_keyword_only: bool,
) -> None:
    """
    Require price_precision to be keyword-only and detect a lost separator.
    """
    model = importlib.import_module("nautilus_trader.model")
    stub_class = _stub_class(_read_stub("model"), "SignificantFiguresTickScheme")
    (method,) = _stub_methods_by_name(stub_class)[method_name]
    if remove_keyword_only:
        method.args.args.extend(method.args.kwonlyargs)
        method.args.defaults.append(ast.Constant(value=Ellipsis))
        method.args.kwonlyargs.clear()
        method.args.kw_defaults.clear()

    label = f"nautilus_trader.model.SignificantFiguresTickScheme.{method_name}"
    mismatches = _compare_signature(
        label,
        method,
        getattr(model.SignificantFiguresTickScheme, method_name),
        ignore_receiver=True,
    )

    if remove_keyword_only:
        assert mismatches == [
            f"{label}.price_precision: stub kind POSITIONAL_OR_KEYWORD, runtime kind KEYWORD_ONLY",
            f"{label}.price_precision: stub default present=True, runtime=False, stub value ...",
        ]
    else:
        assert not mismatches, "\n".join(mismatches)
        assert len(method.args.kwonlyargs) == 1
        assert method.args.kwonlyargs[0].arg == "price_precision"
        assert method.args.kw_defaults == [None]


def test_transaction_stub_escapes_keyword_property() -> None:
    """
    Keep the stub spelling for the Transaction property exposed as a runtime keyword.
    """
    from nautilus_trader.model import Transaction

    transaction = _stub_class(_read_stub("model"), "Transaction")
    (getter,) = _stub_methods_by_name(transaction)["from_"]

    assert ast.unparse(getter) == "@property\ndef from_(self) -> str:\n    ..."
    assert inspect.getattr_static(Transaction, "from").__name__ == "from"
    assert not hasattr(Transaction, "from_")


def test_transaction_stub_escapes_keyword_parameter() -> None:
    """
    Keep the Transaction constructor signature with the keyword escaped in the stub.
    """
    from nautilus_trader.model import Transaction

    transaction = _stub_class(_read_stub("model"), "Transaction")
    (constructor,) = _stub_methods_by_name(transaction)["__new__"]

    names = [
        "chain",
        "hash",
        "block_hash",
        "block_number",
        "from",
        "to",
        "gas",
        "gas_price",
        "transaction_index",
        "value",
    ]

    assert Transaction.__text_signature__ == f"({', '.join(names)})"

    names[4] = "from_"
    parameters = _stub_parameters(constructor.args)
    assert list(parameters) == ["cls", *names]
    assert parameters == dict.fromkeys(
        ["cls", *names],
        (inspect.Parameter.POSITIONAL_OR_KEYWORD, None),
    )
    assert [ast.unparse(arg.annotation) for arg in constructor.args.args[1:]] == [
        "Chain",
        "str",
        "str",
        "int",
        "str",
        "str",
        "str",
        "str",
        "int",
        "str",
    ]


def test_candle_direction_stub_escapes_keyword_variant() -> None:
    """
    Keep the stub spelling and enum base for the runtime None variant.
    """
    from nautilus_trader.indicators import CandleDirection

    stub = _read_stub("indicators")
    direction = _stub_class(stub, "CandleDirection")
    variants = [ast.unparse(node) for node in direction.body if isinstance(node, ast.Assign)]

    assert variants == ["Bull = ...", "None_ = ...", "Bear = ..."]
    assert len(direction.bases) == 1
    assert ast.unparse(direction.bases[0]) == "enum.Enum"
    _assert_annotation(stub, direction.bases[0], "enum.Enum", package="nautilus_trader.indicators")
    assert getattr(CandleDirection, "None") == 0
    assert not hasattr(CandleDirection, "None_")


def test_coinapi_trade_return_annotation() -> None:
    """
    Require the CoinAPI trade awaitable annotation and the imports that resolve it.
    """
    stub = _read_stub("adapters", "coinapi")
    loader = _stub_class(stub, "CoinApiDataLoader")
    signatures = _stub_methods_by_name(loader)["request_trades"]

    assert len(signatures) == 1, "request_trades must have one stub signature"
    method = signatures[0]
    assert isinstance(method, ast.FunctionDef), "request_trades must return its awaitable directly"
    assert ast.unparse(method.returns) == "typing.Awaitable[list[model.TradeTick]]"
    package = "nautilus_trader.adapters.coinapi"
    expected = "typing.Awaitable[list[nautilus_trader.model.TradeTick]]"
    _assert_annotation(stub, method.returns, expected, package=package)

    method.returns = None
    with pytest.raises(AssertionError, match="Annotation resolved to None"):
        _assert_annotation(stub, method.returns, expected, package=package)


def test_blockchain_pool_snapshot_annotations() -> None:
    """
    Resolve both package aliases used by the pool snapshot loader.
    """
    stub = _read_stub("adapters", "blockchain")
    (load_snapshot,) = _stub_methods_by_name(stub)["load_pool_snapshot"]
    parameter = load_snapshot.args.args[0].annotation
    package = "nautilus_trader.adapters.blockchain"

    assert ast.unparse(parameter) == "infrastructure.PostgresConnectOptions"
    assert ast.unparse(load_snapshot.returns) == "model.PoolSnapshot | None"
    _assert_annotation(
        stub,
        parameter,
        "nautilus_trader.infrastructure.PostgresConnectOptions",
        package=package,
    )
    _assert_annotation(
        stub,
        load_snapshot.returns,
        "nautilus_trader.model.PoolSnapshot | None",
        package=package,
    )


def test_coinapi_config_properties_match_runtime() -> None:
    """
    Require the complete read-only property surface and its generated types.
    """
    from nautilus_trader.adapters.coinapi import CoinApiDataClientConfig
    from nautilus_trader.adapters.coinapi import CoinApiInstrumentSelection
    from nautilus_trader.model import InstrumentId

    instrument_id = InstrumentId.from_str("BTC-USD.COINBASE")
    selection = CoinApiInstrumentSelection("COINBASE", [instrument_id])
    config = CoinApiDataClientConfig(instruments=[selection], min_request_interval_ms=43)
    stub = _read_stub("adapters", "coinapi")

    expected_properties = [
        (
            config,
            {
                "base_url_http": "str | None",
                "base_url_ws": "str | None",
                "book_snapshot_timeout_secs": "int",
                "credit_budget": "int",
                "has_proxy_url": "bool",
                "http_timeout_secs": "int",
                "instruments": "list[CoinApiInstrumentSelection]",
                "max_concurrent_requests": "int",
                "max_retries": "int",
                "min_request_interval_ms": "int | None",
                "price_precisions": "dict[model.InstrumentId, int]",
                "retry_delay_initial_ms": "int",
                "retry_delay_max_ms": "int",
                "retry_max_elapsed_ms": "int",
                "transport_backend": "network.TransportBackend",
            },
        ),
        (
            selection,
            {
                "exchange_id": "str",
                "filter_asset_id": "str | None",
                "filter_symbol_id": "str | None",
                "instrument_ids": "list[model.InstrumentId]",
            },
        ),
    ]

    for instance, expected in expected_properties:
        runtime_class = type(instance)
        stub_class = _stub_class(stub, runtime_class.__name__)
        accessors = {
            name: declarations
            for name, declarations in _stub_methods_by_name(stub_class).items()
            if any(_stub_function_kind(node) != "method" for node in declarations)
        }
        assert accessors.keys() == expected.keys()

        for name, declarations in accessors.items():
            (getter,) = declarations
            assert _stub_function_kind(getter) == "property", name
            assert getter.returns is not None, name
            assert ast.unparse(getter.returns) == expected[name], name
            value = getattr(instance, name)
            with pytest.raises(AttributeError):
                setattr(instance, name, value)

    assert config.min_request_interval_ms == 43
    assert CoinApiDataClientConfig().min_request_interval_ms is None


def test_fx_next_start_datetime_annotations() -> None:
    """
    Require the input and return annotations to resolve to datetime.datetime.
    """
    stub = _read_stub("trading")
    (function,) = _stub_methods_by_name(stub)["fx_next_start"]
    assert isinstance(function, ast.FunctionDef), "fx_next_start must return its datetime directly"
    time_now = next(arg for arg in function.args.args if arg.arg == "time_now")

    package = "nautilus_trader.trading"
    _assert_annotation(stub, time_now.annotation, "datetime.datetime", package=package)
    _assert_annotation(stub, function.returns, "datetime.datetime", package=package)


def test_catalog_data_type_union_annotations() -> None:
    """
    Preserve all catalog selector types in input and output annotations.
    """
    stub = _read_stub("persistence")
    package = "nautilus_trader.persistence"
    union = (
        "nautilus_trader.model.NautilusDataType | "
        "nautilus_trader.model.NautilusRecordType | "
        "nautilus_trader.model.NautilusInstrumentType"
    )
    catalog = _stub_class(stub, "ParquetDataCatalog")
    (list_data_types,) = _stub_methods_by_name(catalog)["list_data_types"]
    _assert_annotation(stub, list_data_types.returns, f"list[{union}]", package=package)

    writer = _stub_class(stub, "StreamingFeatherWriter")
    (get_next_rotation_time,) = _stub_methods_by_name(writer)["get_next_rotation_time"]
    (data_type,) = (arg for arg in get_next_rotation_time.args.args if arg.arg == "data_type")
    _assert_annotation(stub, data_type.annotation, union, package=package)


def test_catalog_backend_omits_rich_compare_slot() -> None:
    """
    Keep the native comparison slot out of the public stub.
    """
    from nautilus_trader.persistence import CatalogBackend

    stub_class = _stub_class(_read_stub("persistence"), "CatalogBackend")
    assert "__richcmp__" not in _stub_methods_by_name(stub_class)
    assert not hasattr(CatalogBackend, "__richcmp__")


@pytest.mark.parametrize("method_name", ["from_json", "from_msgpack"])
def test_quote_tick_deserializer_annotations(method_name: str) -> None:
    """
    Require bytes input and a quote result for both native deserializers.
    """
    stub_class = _stub_class(_read_stub("model"), "QuoteTick")
    (method,) = _stub_methods_by_name(stub_class)[method_name]
    (data,) = method.args.args
    assert data.arg == "data"
    assert ast.unparse(data.annotation) == "bytes"
    assert ast.unparse(method.returns) == "QuoteTick"
    assert [ast.unparse(decorator) for decorator in method.decorator_list] == ["staticmethod"]


@pytest.mark.parametrize(
    ("package", "class_name", "method_name", "parameter", "expected"),
    [
        (
            "adapters.blockchain",
            "BlockchainDataClientConfig",
            "dex_ids",
            None,
            "list[nautilus_trader.model.DexType]",
        ),
        (
            "common",
            "DataActor",
            "subscribe_blocks",
            "chain",
            "nautilus_trader.model.Blockchain",
        ),
        (
            "common",
            "DataActor",
            "unsubscribe_blocks",
            "chain",
            "nautilus_trader.model.Blockchain",
        ),
    ],
)
def test_defi_stub_annotations_resolve_to_model(
    package: str,
    class_name: str,
    method_name: str,
    parameter: str | None,
    expected: str,
) -> None:
    """
    Resolve references to DeFi types through their owning stub.
    """
    stub = _read_stub(*package.split("."))
    (method,) = _stub_methods_by_name(_stub_class(stub, class_name))[method_name]
    annotation = method.returns
    if parameter is not None:
        annotation = next(arg.annotation for arg in method.args.args if arg.arg == parameter)

    _assert_annotation(stub, annotation, expected, package=f"nautilus_trader.{package}")


def test_stub_annotation_resolves_relative_import() -> None:
    """
    Resolve an equivalent relative type import in an adapter stub.
    """
    stub = ast.parse("from ... import model")
    annotation = ast.parse("list[model.TradeTick]", mode="eval").body

    _assert_annotation(
        stub,
        annotation,
        "list[nautilus_trader.model.TradeTick]",
        package="nautilus_trader.adapters.coinapi",
    )


def test_stub_new_rejects_optional_required_argument() -> None:
    """
    Detect a default added to a required constructor argument.
    """
    model = importlib.import_module("nautilus_trader.model")
    stub_class = _stub_class(_read_stub("model"), "AccountBalance")
    (constructor,) = _stub_methods_by_name(stub_class)["__new__"]
    label = "nautilus_trader.model.AccountBalance"

    assert _signature_mismatches(label, stub_class, model.AccountBalance) == []

    constructor.args.defaults.append(ast.Constant(Ellipsis))

    assert _signature_mismatches(label, stub_class, model.AccountBalance) == [
        f"{label}.__new__.free: stub default present=True, runtime=False, stub value ...",
    ]


def _read_stub(*parts: str) -> ast.Module:
    return ast.parse(STUB_ROOT.joinpath(*parts, "__init__.pyi").read_text(encoding="utf-8"))


def _stub_class(stub: ast.Module, name: str) -> ast.ClassDef:
    return next(node for node in stub.body if isinstance(node, ast.ClassDef) and node.name == name)


def _assert_annotation(
    stub: ast.Module,
    node: ast.expr | None,
    expected: str,
    *,
    package: str,
) -> None:
    imports = {}
    module_imports = {}

    for statement in stub.body:
        if isinstance(statement, ast.Import):
            for alias in statement.names:
                root = alias.name.split(".")[0]
                name = alias.asname or root
                module_imports[name] = alias.name
                imports[name] = alias.name if alias.asname else root
        elif isinstance(statement, ast.ImportFrom):
            source = "." * statement.level + (statement.module or "")
            module = importlib.util.resolve_name(source, package)
            imports.update(
                (alias.asname or alias.name, f"{module}.{alias.name}") for alias in statement.names
            )

    class QualifyNames(ast.NodeTransformer):
        def visit_Name(self, name: ast.Name) -> ast.expr:
            if name.id == "list" and name.id not in imports:
                return name

            assert name.id in imports, f"Missing import for annotation name {name.id}"
            if name.id in module_imports:
                importlib.import_module(module_imports[name.id])

            return ast.parse(imports[name.id], mode="eval").body

    resolved = ast.unparse(QualifyNames().visit(node)) if node is not None else None
    assert resolved == expected, f"Annotation resolved to {resolved!r}, expected {expected}"


def _signature_mismatches(
    label: str,
    stub: ast.ClassDef | ast.Module,
    runtime: object,
) -> list[str]:
    mismatches = []
    is_class = isinstance(stub, ast.ClassDef)
    for name, functions in _stub_methods_by_name(stub).items():
        is_constructor = is_class and name in {"__init__", "__new__"}
        if name.startswith("__") and not is_constructor:
            continue

        methods = [function for function in functions if _stub_function_kind(function) == "method"]
        if not methods:
            continue

        callable_name = f"{label}.{name}"
        if len(methods) != 1:
            mismatches.append(f"{callable_name}: multiple stub signatures")
            continue

        function = methods[0]
        decorators = {ast.unparse(decorator) for decorator in function.decorator_list}

        if is_class and not is_constructor:
            stub_kind = next(
                (kind for kind in ("classmethod", "staticmethod") if kind in decorators),
                "instance method",
            )
            runtime_kind = _runtime_binding_kind(runtime, name)
            if stub_kind != runtime_kind:
                mismatches.append(
                    f"{callable_name}: stub binding {stub_kind}, runtime binding {runtime_kind}",
                )
                continue

        callable_at_runtime = runtime if is_constructor else getattr(runtime, name, None)
        mismatches.extend(
            _compare_signature(
                callable_name,
                function,
                callable_at_runtime,
                ignore_receiver=is_constructor or (is_class and "staticmethod" not in decorators),
            ),
        )

    return mismatches


def _runtime_binding_kind(runtime_class: object, name: str) -> str:
    descriptor = inspect.getattr_static(runtime_class, name, None)
    if isinstance(descriptor, (classmethod, ClassMethodDescriptorType)):
        return "classmethod"

    if isinstance(descriptor, staticmethod):
        return "staticmethod"

    return "instance method"


def _compare_signature(
    label: str,
    function: ast.FunctionDef | ast.AsyncFunctionDef,
    runtime: object,
    *,
    ignore_receiver: bool,
) -> list[str]:
    try:
        runtime_parameters = dict(inspect.signature(runtime).parameters)
    except (TypeError, ValueError):
        return []

    stub_parameters = _stub_parameters(function.args)
    if ignore_receiver:
        stub_first = next(iter(stub_parameters), None)
        if stub_first not in {"self", "cls"}:
            return [f"{label}: missing stub receiver"]

        stub_parameters.pop(stub_first)

        runtime_first = next(iter(runtime_parameters), None)
        if runtime_first in {"self", "cls"}:
            runtime_parameters.pop(runtime_first)

    if list(stub_parameters) != list(runtime_parameters):
        return [
            f"{label}: stub parameters {list(stub_parameters)}, runtime {list(runtime_parameters)}",
        ]

    mismatches = []

    for name, (kind, default) in stub_parameters.items():
        parameter = runtime_parameters[name]
        key = f"{label}.{name}"
        if kind != parameter.kind:
            mismatches.append(f"{key}: stub kind {kind.name}, runtime kind {parameter.kind.name}")

        mismatch = _default_mismatch(key, default, parameter.default)
        if mismatch:
            mismatches.append(mismatch)

    return mismatches


def _default_mismatch(label: str, stub_default: ast.expr | None, runtime_default: object) -> str:
    stub_has_default = stub_default is not None
    runtime_has_default = runtime_default is not inspect.Parameter.empty
    if stub_has_default != runtime_has_default:
        mismatch = (
            f"{label}: stub default present={stub_has_default}, runtime={runtime_has_default}"
        )

        if stub_default is not None:
            mismatch += f", stub value {ast.unparse(stub_default)}"

        return mismatch

    if stub_default is None or runtime_default is Ellipsis:
        return ""

    try:
        value = ast.literal_eval(stub_default)
    except (TypeError, ValueError):
        return ""

    if value is not Ellipsis and value != runtime_default:
        return f"{label}: stub default {value!r}, runtime {runtime_default!r}"

    return ""


def _stub_methods_by_name(
    stub_class: ast.ClassDef | ast.Module,
) -> dict[str, list[ast.FunctionDef | ast.AsyncFunctionDef]]:
    methods: dict[str, list[ast.FunctionDef | ast.AsyncFunctionDef]] = {}

    for node in stub_class.body:
        if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)):
            methods.setdefault(node.name, []).append(node)

    return methods


def _stub_parameters(
    args: ast.arguments,
) -> dict[str, tuple[inspect._ParameterKind, ast.expr | None]]:
    positional = args.posonlyargs + args.args
    defaults = [None] * (len(positional) - len(args.defaults)) + list(args.defaults)
    parameters = {
        arg.arg: (
            inspect.Parameter.POSITIONAL_ONLY
            if index < len(args.posonlyargs)
            else inspect.Parameter.POSITIONAL_OR_KEYWORD,
            default,
        )
        for index, (arg, default) in enumerate(zip(positional, defaults, strict=True))
    }

    if args.vararg:
        parameters[args.vararg.arg] = (inspect.Parameter.VAR_POSITIONAL, None)

    parameters.update(
        (arg.arg, (inspect.Parameter.KEYWORD_ONLY, default))
        for arg, default in zip(args.kwonlyargs, args.kw_defaults, strict=True)
    )

    if args.kwarg:
        parameters[args.kwarg.arg] = (inspect.Parameter.VAR_KEYWORD, None)

    return parameters


def test_infrastructure_stub_exposes_configs_and_factories() -> None:
    """
    Keep generated bindings limited to configuration and factory entry points.
    """
    stub = ast.parse((STUB_ROOT / "infrastructure" / "__init__.pyi").read_text(encoding="utf-8"))
    classes = {node.name for node in stub.body if isinstance(node, ast.ClassDef)}

    assert classes == {
        "PostgresCacheConfig",
        "PostgresConnectOptions",
        "RedisCacheConfig",
        "RedisMessageBusConfig",
        "RedisMessageBusFactory",
    }


def _iter_supported_stub_configs(adapter: object) -> object:
    for stub_file in sorted(STUB_ROOT.rglob("__init__.pyi")):
        relative_package = stub_file.relative_to(STUB_ROOT).parent
        module_name = _module_name_from_stub_path(relative_package)
        is_adapter = module_name.startswith("nautilus_trader.adapters.")
        if adapter is not None and is_adapter != adapter:
            continue

        for stub_class in (
            node
            for node in ast.parse(stub_file.read_text(encoding="utf-8")).body
            if isinstance(node, ast.ClassDef) and node.name.endswith("Config")
        ):
            if any(
                isinstance(node, ast.FunctionDef) and node.name in {"__init__", "__new__"}
                for node in stub_class.body
            ):
                yield module_name, stub_class


def test_non_adapter_config_constructors_have_runtime_readback() -> None:
    """
    Test non adapter config constructors have runtime readback.
    """
    mismatches = []

    for module_name, stub_class in _iter_supported_stub_configs(adapter=False):
        module = importlib.import_module(module_name)
        mismatches.extend(
            _config_constructor_readback_mismatches(module_name, module, stub_class),
        )

    assert mismatches == [], "Non-adapter config readback drift:\n" + "\n".join(mismatches)


def test_adapter_config_constructors_have_runtime_readback() -> None:
    """
    Test adapter config constructors have runtime readback.
    """
    mismatches = []

    for module_name, stub_class in _iter_supported_stub_configs(adapter=True):
        module = importlib.import_module(module_name)
        mismatches.extend(
            _config_constructor_readback_mismatches(
                module_name,
                module,
                stub_class,
            ),
        )

    assert mismatches == [], "Adapter config readback drift:\n" + "\n".join(mismatches)


def test_adapter_config_readback_returns_constructor_values(tmp_path: Path) -> None:
    """
    Test adapter config readback returns constructor values.
    """
    from nautilus_trader.adapters.architect_ax import AxDataClientConfig
    from nautilus_trader.adapters.betfair import BetfairDataClientConfig
    from nautilus_trader.adapters.betfair import BetfairExecutionClientConfig
    from nautilus_trader.adapters.bybit import BybitDataClientConfig
    from nautilus_trader.adapters.databento import DatabentoDataClientConfig
    from nautilus_trader.adapters.interactive_brokers import DockerizedIBGatewayConfig

    ax_config = AxDataClientConfig(
        base_url_http="https://ax.example.test",
        proxy_url="http://user:password@proxy.example.test",
        http_timeout_secs=17,
    )

    betfair_config = BetfairDataClientConfig(
        username="readback-user",
        password="readback-password",
        app_key="readback-app-key",
        proxy_url="http://user:password@proxy.example.test",
        event_type_ids=[7, 9],
        stream_heartbeat_secs=43,
        book_snapshot_timeout_secs=0,
    )

    betfair_exec_config = BetfairExecutionClientConfig(username="exec-readback-user")

    bybit_config = BybitDataClientConfig(
        instrument_status_poll_secs=23,
        book_snapshot_timeout_secs=0,
    )

    databento_config = DatabentoDataClientConfig(
        api_key="readback-api-key",
        publishers_filepath=tmp_path / "publishers.json",
        use_exchange_as_venue=True,
        bars_timestamp_on_close=False,
        venue_dataset_map={"XNAS": "XNAS.ITCH"},
    )

    ib_gateway_config = DockerizedIBGatewayConfig(username="ib-readback-user")

    assert ax_config.base_url_http == "https://ax.example.test"
    assert ax_config.http_timeout_secs == 17
    assert ax_config.has_proxy_url is True
    assert betfair_config.username == "readback-user"
    assert betfair_exec_config.username == "exec-readback-user"
    assert betfair_config.event_type_ids == ["7", "9"]
    assert betfair_config.stream_heartbeat_secs == 43
    assert betfair_config.has_proxy_url is True
    assert betfair_config.book_snapshot_timeout_secs == 0
    assert bybit_config.instrument_status_poll_secs == 23
    assert bybit_config.book_snapshot_timeout_secs == 0
    assert databento_config.publishers_filepath == tmp_path / "publishers.json"
    assert databento_config.use_exchange_as_venue is True
    assert databento_config.bars_timestamp_on_close is False
    assert databento_config.venue_dataset_map == {"XNAS": "XNAS.ITCH"}
    assert ib_gateway_config.username == "ib-readback-user"


def test_adapter_config_runtime_setter_policy(tmp_path: Path) -> None:
    """
    Test adapter config runtime setter policy.
    """
    from nautilus_trader.adapters.architect_ax import AxDataClientConfig
    from nautilus_trader.adapters.interactive_brokers import DockerizedIBGatewayConfig
    from nautilus_trader.adapters.interactive_brokers import InteractiveBrokersDataClientConfig
    from nautilus_trader.adapters.interactive_brokers import InteractiveBrokersExecutionClientConfig
    from nautilus_trader.adapters.interactive_brokers import (
        InteractiveBrokersInstrumentProviderConfig,
    )

    readonly_config = AxDataClientConfig(base_url_http="https://ax.example.test")
    gateway_config = DockerizedIBGatewayConfig()
    provider_config = InteractiveBrokersInstrumentProviderConfig()
    data_config = InteractiveBrokersDataClientConfig()
    exec_config = InteractiveBrokersExecutionClientConfig()

    with pytest.raises(AttributeError):
        readonly_config.base_url_http = "https://changed.example.test"

    for config_class in (
        InteractiveBrokersDataClientConfig,
        InteractiveBrokersExecutionClientConfig,
    ):
        with pytest.raises(ValueError, match="is not wired into the Rust/PyO3 IB"):
            config_class(dockerized_gateway=gateway_config)

    provider_config.cache_path = str(tmp_path)
    data_config.instrument_provider = provider_config
    exec_config.instrument_provider = provider_config

    assert data_config.instrument_provider.cache_path == str(tmp_path)
    assert exec_config.instrument_provider.cache_path == str(tmp_path)
    assert provider_config.cache_path == str(tmp_path)


def test_adapter_config_secret_values_are_not_exposed(tmp_path: Path) -> None:
    """
    Test adapter config secret values are not exposed.
    """
    from nautilus_trader.adapters.blockchain import BlockchainProviderIdentity
    from nautilus_trader.model import AccountId
    from nautilus_trader.model import Blockchain
    from nautilus_trader.model import Chain
    from nautilus_trader.model import DexType
    from nautilus_trader.model import TraderId

    provider_identity = BlockchainProviderIdentity(
        provider_id="provider",
        operator_id="operator",
        failure_domain_ids=["failure-domain"],
    )

    required_values = {
        "account_id": AccountId("VENUE-001"),
        "base_fee_buffer_bps": 100,
        "chain": Chain(Blockchain.ARBITRUM, 42161),
        "client_id": AccountId("BLOCKCHAIN-001"),
        "dex_ids": [DexType.UNISWAP_V3],
        "funder": "0x3333333333333333333333333333333333333333",
        "gas_buffer_bps": 100,
        "gas_limit": 1_000_000,
        "identity": provider_identity,
        "max_fee_per_gas_wei": 100_000_000_000,
        "publishers_filepath": tmp_path / "publishers.json",
        "router_addresses": ["0x1111111111111111111111111111111111111111"],
        "signer_private_key_env": "SIGNER_PRIVATE_KEY",
        "trader_id": TraderId("TRADER-001"),
        "wallet_address": "0x2222222222222222222222222222222222222222",
        "weth_address": "0x3333333333333333333333333333333333333333",
    }

    failures = []

    for stub_file in sorted((STUB_ROOT / "adapters").glob("*/__init__.pyi")):
        relative_package = stub_file.relative_to(STUB_ROOT).parent
        module_name = _module_name_from_stub_path(relative_package)
        module = importlib.import_module(module_name)
        for stub_class in (
            node
            for node in ast.parse(stub_file.read_text(encoding="utf-8")).body
            if isinstance(node, ast.ClassDef) and node.name.endswith("Config")
        ):
            runtime_class = getattr(module, stub_class.name)
            signature = inspect.signature(runtime_class)
            secret_parameters = [
                name for name in signature.parameters if name in ADAPTER_CONFIG_SECRET_FIELDS
            ]

            if not secret_parameters:
                continue

            kwargs = {name: f"raw-secret-{name}" for name in secret_parameters}
            for parameter in signature.parameters.values():
                if parameter.default is not inspect.Parameter.empty or parameter.name in kwargs:
                    continue

                if parameter.name not in required_values:
                    failures.append(
                        f"{module_name}.{stub_class.name}: no value for required {parameter.name}",
                    )
                    break
                kwargs[parameter.name] = required_values[parameter.name]
            else:
                config = runtime_class(**kwargs)
                representations = (repr(config), str(config))

                for parameter_name in secret_parameters:
                    secret_value = kwargs[parameter_name]
                    if inspect.getattr_static(runtime_class, parameter_name, None) is not None:
                        failures.append(
                            f"{module_name}.{stub_class.name}.{parameter_name}: raw property exists",
                        )

                    if any(secret_value in representation for representation in representations):
                        failures.append(
                            f"{module_name}.{stub_class.name}.{parameter_name}: value in representation",
                        )

    assert failures == [], "Adapter config secret policy drift:\n" + "\n".join(failures)


def test_adapter_config_sensitive_readback_values_are_not_represented() -> None:
    """
    Test adapter config sensitive readback values are not represented.
    """
    from nautilus_trader.adapters.betfair import BetfairDataClientConfig
    from nautilus_trader.adapters.betfair import BetfairExecutionClientConfig
    from nautilus_trader.adapters.blockchain import BlockchainDataClientConfig
    from nautilus_trader.adapters.derive import DeriveDataClientConfig
    from nautilus_trader.adapters.dydx import DydxDataClientConfig
    from nautilus_trader.adapters.interactive_brokers import DockerizedIBGatewayConfig
    from nautilus_trader.infrastructure import PostgresConnectOptions
    from nautilus_trader.model import Chain
    from nautilus_trader.model import DexType

    sentinel = "raw-sensitive-value"

    configs = [
        BetfairDataClientConfig(username=sentinel),
        BetfairExecutionClientConfig(username=sentinel),
        BlockchainDataClientConfig(
            chain=Chain.ARBITRUM(),
            dex_ids=[DexType.UNISWAP_V3],
            http_rpc_url="https://arb1.arbitrum.io/rpc",
            postgres_cache_database_config=PostgresConnectOptions(
                host="localhost",
                port=5432,
                user="user",
                password=sentinel,
                database="database",
            ),
            proxy_url=f"http://{sentinel}@proxy.example.test",
        ),
        DeriveDataClientConfig(proxy_url=f"http://{sentinel}@proxy.example.test"),
        DydxDataClientConfig(proxy_url=f"http://{sentinel}@proxy.example.test"),
        DockerizedIBGatewayConfig(username=sentinel),
    ]

    assert all(sentinel not in repr(config) for config in configs)
    assert all(sentinel not in str(config) for config in configs)


def _config_constructor_readback_mismatches(
    module_name: object,
    module: object,
    stub_class: object,
) -> object:
    constructor = next(
        (
            node
            for node in stub_class.body
            if isinstance(node, ast.FunctionDef) and node.name in {"__init__", "__new__"}
        ),
        None,
    )

    if constructor is None:
        return []

    mismatches = []
    runtime_class = getattr(module, stub_class.name)
    properties = {
        node.name
        for node in stub_class.body
        if isinstance(node, ast.FunctionDef)
        and any(
            isinstance(decorator, ast.Name) and decorator.id == "property"
            for decorator in node.decorator_list
        )
    }
    setters = {
        node.name
        for node in stub_class.body
        if isinstance(node, ast.FunctionDef)
        and any(
            isinstance(decorator, ast.Attribute) and decorator.attr == "setter"
            for decorator in node.decorator_list
        )
    }
    expected_setters = WRITABLE_CONFIG_PROPERTIES.get((module_name, stub_class.name), set())
    if setters != expected_setters:
        mismatches.append(
            f"{module_name}.{stub_class.name}: setters {sorted(setters)}, "
            f"expected {sorted(expected_setters)}",
        )

    positional_parameters = [*constructor.args.posonlyargs, *constructor.args.args]
    parameters = [*positional_parameters[1:], *constructor.args.kwonlyargs]
    for parameter in parameters:
        if parameter.arg.startswith("_"):
            continue

        field_key = (module_name, stub_class.name, parameter.arg)

        if module_name.startswith("nautilus_trader.adapters."):
            readback_name, policy_mismatches = _adapter_config_field_policy(
                runtime_class,
                properties,
                field_key,
            )
            mismatches.extend(policy_mismatches)

            if readback_name is None:
                continue
        else:
            readback_name = _config_readback_name(field_key)

        mismatches.extend(
            _config_readback_descriptor_mismatches(
                runtime_class,
                properties,
                field_key,
                readback_name,
            ),
        )

    return mismatches


def _config_readback_name(field_key: object) -> object:
    module_name, _, field_name = field_key
    if not module_name.startswith("nautilus_trader.adapters."):
        return CONFIG_READBACK_REPLACEMENTS.get(field_key, field_name)

    if field_key in ADAPTER_CONFIG_CONSTRUCTOR_ONLY_FIELDS:
        return None

    if field_name in ADAPTER_CONFIG_SECRET_FIELDS:
        return ADAPTER_CONFIG_FIELD_READBACK_REPLACEMENTS.get(field_key)
    return ADAPTER_CONFIG_FIELD_READBACK_REPLACEMENTS.get(
        field_key,
        ADAPTER_CONFIG_READBACK_REPLACEMENTS.get(field_name, field_name),
    )


def _adapter_config_field_policy(
    runtime_class: object,
    properties: object,
    field_key: object,
) -> object:
    module_name, class_name, field_name = field_key
    raw_property_exists = (
        field_name in properties
        or inspect.getattr_static(runtime_class, field_name, None) is not None
    )
    mismatches = []

    if field_key in ADAPTER_CONFIG_CONSTRUCTOR_ONLY_FIELDS:
        if raw_property_exists:
            mismatches.append(
                f"{module_name}.{class_name}.{field_name}: constructor-only field exposed",
            )
        readback_name = None
    elif field_name in ADAPTER_CONFIG_SECRET_FIELDS:
        if raw_property_exists:
            mismatches.append(
                f"{module_name}.{class_name}.{field_name}: raw secret property exposed",
            )
        readback_name = _config_readback_name(field_key)
    else:
        readback_name = _config_readback_name(field_key)

        if readback_name != field_name and raw_property_exists:
            mismatches.append(
                f"{module_name}.{class_name}.{field_name}: "
                f"raw property exposed alongside {readback_name}",
            )

    return readback_name, mismatches


def _config_readback_descriptor_mismatches(
    runtime_class: object,
    properties: object,
    field_key: object,
    readback_name: object,
) -> object:
    module_name, class_name, field_name = field_key
    if readback_name not in properties:
        return [f"{module_name}.{class_name}.{field_name}: missing property {readback_name}"]

    descriptor = inspect.getattr_static(runtime_class, readback_name, None)
    if descriptor is None:
        return [f"{module_name}.{class_name}.{readback_name}: missing at runtime"]

    if not inspect.isdatadescriptor(descriptor):
        return [f"{module_name}.{class_name}.{readback_name}: not a data descriptor"]

    if callable(descriptor):
        return [f"{module_name}.{class_name}.{readback_name}: exposed as method"]
    return []


def test_supported_config_py_new_and_getters_match_rust_fields() -> None:
    """
    Test supported config py new and getters match rust fields.
    """
    configs = list(_iter_supported_stub_configs(adapter=None))
    assert {(module_name, stub_class.name) for module_name, stub_class in configs} == {
        (module_name, stub_class.name)
        for adapter in (False, True)
        for module_name, stub_class in _iter_supported_stub_configs(adapter)
    }
    source_inventory = _rust_config_source_inventory(
        {stub_class.name for _, stub_class in configs},
    )
    mismatches = []

    for module_name, stub_class in configs:
        label = f"{module_name}.{stub_class.name}"
        source = source_inventory[stub_class.name]
        stub_params = _stub_constructor_param_names(stub_class)
        constructor_params = source["constructor_params"]
        if source["struct_count"] != 1:
            mismatches.append(f"{label}: Rust struct count {source['struct_count']}")
            continue

        if stub_params != constructor_params:
            mismatches.append(
                f"{label}: stub/PyO3 constructor mismatch "
                f"stub={sorted(stub_params)}, source={sorted(constructor_params)}",
            )

        source_readbacks = 0

        for field_name in sorted(stub_params):
            readback_name = _config_readback_name((module_name, stub_class.name, field_name))
            if readback_name is None:
                continue

            if readback_name not in source["getters"]:
                mismatches.append(f"{label}.{field_name}: missing PyO3 getter {readback_name}")
            else:
                source_readbacks += 1

        if (
            not source["struct_fields"]
            or not stub_params
            or not constructor_params
            or not source["struct_fields"] & constructor_params
            or source_readbacks == 0
        ):
            mismatches.append(
                f"{label}: vacuous parity fields={len(source['struct_fields'])}, "
                f"constructor={len(constructor_params)}, "
                f"source readbacks={source_readbacks}",
            )

    assert mismatches == [], "Rust/PyO3 config parity drift:\n" + "\n".join(mismatches)


def test_pyo3_constructor_params_stop_at_new_function() -> None:
    """
    Test pyo3 constructor params stop at new function.
    """
    impl_block = """
        #[new]
        fn py_new(config: String) -> Self {
            Self { config }
        }

        #[pyo3(signature = (other=None))]
        fn later(other: Option<String>) {}
    """

    assert _pyo3_constructor_param_names([impl_block]) == {"config"}


def test_pyo3_getter_names_handle_supported_name_forms() -> None:
    """
    Test pyo3 getter names handle supported name forms.
    """
    impl_block = """
        #[getter("quoted")]
        fn py_quoted(&self) -> String {
            String::new()
        }

        #[getter]
        /// The word fn must not truncate the attribute scan.
        #[pyo3(name = "renamed")]
        fn py_renamed(&self) -> String {
            String::new()
        }

        #[getter]
        fn get_value(&self) -> String {
            String::new()
        }
    """

    assert _pyo3_getter_names(impl_block) == {"quoted", "renamed", "value"}


def test_rust_function_signature_skips_visibility_parentheses() -> None:
    """
    Test rust function signature skips visibility parentheses.
    """
    content = "pub(crate) fn py_new(value: String) -> Self { Self { value } }"

    assert _rust_function_signature_after_position(content, 0) == (
        "py_new",
        "value: String",
        0,
    )


def _rust_config_source_inventory(config_names: object) -> object:
    (
        struct_blocks,
        impl_blocks,
        getter_macro_blocks,
        macro_blocks,
        macro_invocations,
    ) = _collect_rust_config_source_blocks(config_names)
    inventory = {}

    for class_name in config_names:
        structs = struct_blocks.get(class_name, [])
        rust_fields = set().union(
            *(set(RUST_STRUCT_FIELD_RE.findall(block)) for block in structs),
        )
        class_impls = impl_blocks.get(class_name, [])
        getters = set()
        for block in class_impls:
            getters.update(_pyo3_getter_names(block))

        for block in getter_macro_blocks.get(class_name, []):
            getters.update(RUST_STRUCT_FIELD_RE.findall(block))

        for macro_key in macro_invocations.get(class_name, []):
            macro_block = macro_blocks.get(macro_key)
            if macro_block is not None:
                getters.update(_pyo3_getter_names(macro_block))

        inventory[class_name] = {
            "struct_count": len(structs),
            "struct_fields": rust_fields,
            "constructor_params": _pyo3_constructor_param_names(class_impls),
            "getters": getters,
        }

    return inventory


# Each branch indexes a distinct Rust form during the same file pass
def _collect_rust_config_source_blocks(config_names: object):  # noqa: C901
    struct_blocks = {}
    impl_blocks = {}
    getter_macro_blocks = {}
    macro_blocks = {}
    macro_invocations = {}

    for rust_file in sorted(WORKSPACE_ROOT.glob("crates/**/src/**/*.rs")):
        content = rust_file.read_text(encoding="utf-8")
        for match in RUST_CONFIG_STRUCT_RE.finditer(content):
            class_name = match.group(1)
            if class_name in config_names:
                struct_blocks.setdefault(class_name, []).append(
                    _rust_block_after_position(content, match.start()),
                )

        for match in RUST_CONFIG_IMPL_RE.finditer(content):
            class_name = match.group(1)
            if class_name.startswith("Py") and class_name[2:] in config_names:
                class_name = class_name[2:]

            if class_name in config_names:
                impl_blocks.setdefault(class_name, []).append(
                    _rust_block_after_position(content, match.start()),
                )

        for match in RUST_CONFIG_GETTER_MACRO_RE.finditer(content):
            class_name = match.group(1)
            if class_name in config_names:
                getter_macro_blocks.setdefault(class_name, []).append(
                    _rust_block_after_position(content, match.start()),
                )

        for match in RUST_MACRO_RE.finditer(content):
            macro_blocks[(rust_file, match.group(1))] = _rust_block_after_position(
                content,
                match.start(),
            )

        for match in RUST_CONFIG_MACRO_INVOCATION_RE.finditer(content):
            macro_name, class_name = match.groups()
            if class_name in config_names:
                macro_invocations.setdefault(class_name, []).append(
                    (rust_file, macro_name),
                )

    return (
        struct_blocks,
        impl_blocks,
        getter_macro_blocks,
        macro_blocks,
        macro_invocations,
    )


def _rust_block_after_position(content: object, start: object) -> object:
    open_brace = content.index("{", start)
    depth = 0

    for pos in range(open_brace, len(content)):
        if content[pos] == "{":
            depth += 1
        elif content[pos] == "}":
            depth -= 1
            if depth == 0:
                return content[open_brace + 1 : pos]

    raise AssertionError(f"Could not find Rust block after position {start}")


def _pyo3_constructor_param_names(impl_blocks: object) -> object:
    params = set()

    for block in impl_blocks:
        new_pos = block.find("#[new]")
        if new_pos < 0:
            continue
        _, arguments, function_start = _rust_function_signature_after_position(block, new_pos)
        signature = PYO3_SIGNATURE_RE.search(block, new_pos, function_start)
        if signature is not None:
            for parameter in _split_rust_parameters(signature.group(1)):
                name = parameter.partition("=")[0].strip()
                if name.isidentifier():
                    params.add(name)
            continue

        params.update(_rust_argument_names(arguments))

    return params


def _rust_argument_names(arguments: object) -> object:
    names = set()

    for argument in _split_rust_parameters(arguments):
        name, separator, rust_type = argument.partition(":")
        name = name.strip().removeprefix("mut ").strip()

        if (
            not separator
            or not name
            or name.endswith("self")
            or name.startswith("_")
            or rust_type.strip().startswith("Python<")
        ):
            continue
        names.add(name)

    return names


def _split_rust_parameters(params_str: str) -> list[str]:
    params: list[str] = []
    depth = 0
    current: list[str] = []

    for ch in params_str:
        if ch in "(<[":
            depth += 1
            current.append(ch)
        elif ch in ")>]":
            depth -= 1
            current.append(ch)
        elif ch == "," and depth == 0:
            params.append("".join(current))
            current = []
        else:
            current.append(ch)

    if current:
        params.append("".join(current))
    return params


def _pyo3_getter_names(content: object) -> object:
    getters = set()

    pattern = r'#\[getter(?:\((?:"([^"]+)"|([A-Za-z_]\w*))\))?\]'
    for match in re.finditer(pattern, content):
        function_name, _, function_start = _rust_function_signature_after_position(
            content,
            match.end(),
        )
        attributes = content[match.end() : function_start]
        renamed = re.search(r'#\[pyo3\(\s*name\s*=\s*"([^"]+)"', attributes)
        public_name = renamed.group(1) if renamed is not None else match.group(1) or match.group(2)
        if public_name is None:
            public_name = function_name.removeprefix("get_")
        getters.add(public_name)

    return getters


def _rust_function_signature_after_position(content: object, start: object) -> object:
    match = RUST_FUNCTION_RE.search(content, start)
    if match is None:
        raise AssertionError(f"Could not find Rust function after position {start}")

    open_paren = match.end() - 1
    depth = 0
    close_paren = None

    for pos in range(open_paren, len(content)):
        if content[pos] == "(":
            depth += 1
        elif content[pos] == ")":
            depth -= 1
            if depth == 0:
                close_paren = pos
                break

    if close_paren is None:
        raise AssertionError(f"Could not find Rust function arguments after position {start}")

    return match.group(1), content[open_paren + 1 : close_paren], match.start()


def _stub_constructor_param_names(stub_class: object) -> object:
    constructor = next(
        node
        for node in stub_class.body
        if isinstance(node, ast.FunctionDef) and node.name in {"__init__", "__new__"}
    )
    positional_parameters = [*constructor.args.posonlyargs, *constructor.args.args]
    return {
        argument.arg
        for argument in [*positional_parameters[1:], *constructor.args.kwonlyargs]
        if not argument.arg.startswith("_")
    }


def test_package_stub_exports_portfolio_module() -> None:
    """
    Test package stub exports portfolio module.
    """
    package_stub = (STUB_ROOT / "__init__.pyi").read_text(encoding="utf-8")

    assert "from . import portfolio" in package_stub
    assert '"portfolio"' in package_stub


@pytest.mark.parametrize(
    ("package", "class_name"),
    [
        ("backtest", "SimulationModule"),
        ("common", "DataActor"),
        ("common", "DataActorConfig"),
        ("execution", "FeeModel"),
        ("execution", "FillModel"),
        ("execution", "LatencyModel"),
        ("live", "DataClientConfig"),
        ("live", "ExecutionClientConfig"),
        ("model", "MarginModel"),
        ("risk", "PositionSizer"),
        ("trading", "Controller"),
        ("trading", "ExecutionAlgorithm"),
        ("trading", "ExecutionAlgorithmConfig"),
        ("trading", "Strategy"),
        ("trading", "StrategyConfig"),
        ("adapters.interactive_brokers", "DockerizedIBGatewayConfig"),
        ("adapters.interactive_brokers", "HistoricalInteractiveBrokersClient"),
        ("adapters.interactive_brokers", "InteractiveBrokersDataClientConfig"),
        ("adapters.interactive_brokers", "InteractiveBrokersExecutionClientConfig"),
        ("adapters.interactive_brokers", "InteractiveBrokersInstrumentProviderConfig"),
    ],
)
def test_subclassable_pyclasses_are_not_final_in_stubs(package: str, class_name: str) -> None:
    """
    Preserve subclassability for classes with native subclass metadata.
    """
    stub_class = _stub_class(_read_stub(*package.split(".")), class_name)
    runtime_module = importlib.import_module(f"nautilus_trader.{package}")
    runtime_class = getattr(runtime_module, class_name)

    assert issubclass(type("StubSubclass", (runtime_class,), {}), runtime_class)
    assert {ast.unparse(decorator) for decorator in stub_class.decorator_list}.isdisjoint(
        {"final", "typing.final"},
    )


@pytest.mark.parametrize(
    ("package", "class_name", "has_initializer"),
    [
        ("common", "DataActor", True),
        ("common", "DataActorConfig", False),
        ("trading", "ExecutionAlgorithm", True),
        ("trading", "ExecutionAlgorithmConfig", False),
        ("trading", "Strategy", True),
        ("trading", "StrategyConfig", False),
        ("adapters.interactive_brokers", "DockerizedIBGatewayConfig", False),
        ("adapters.interactive_brokers", "HistoricalInteractiveBrokersClient", False),
        ("adapters.interactive_brokers", "InteractiveBrokersDataClientConfig", False),
        ("adapters.interactive_brokers", "InteractiveBrokersExecutionClientConfig", False),
        ("adapters.interactive_brokers", "InteractiveBrokersInstrumentProviderConfig", False),
    ],
)
def test_subclass_constructor_metadata(
    package: str,
    class_name: str,
    has_initializer: bool,
) -> None:
    """
    Preserve subclass return typing and the native initializer signature.
    """
    stub_class = _stub_class(_read_stub(*package.split(".")), class_name)
    runtime_module = importlib.import_module(f"nautilus_trader.{package}")
    runtime_class = getattr(runtime_module, class_name)
    methods = _stub_methods_by_name(stub_class)
    (constructor,) = methods["__new__"]

    assert ast.unparse(constructor.returns) == "typing.Self"
    assert ("__init__" in methods) == has_initializer
    if has_initializer:
        (initializer,) = methods["__init__"]
        assert [arg.arg for arg in initializer.args.args] == ["self", "config"]
    assert (
        _signature_mismatches(
            f"nautilus_trader.{package}.{class_name}",
            stub_class,
            runtime_class,
        )
        == []
    )


def test_stub_enum_variants_match_runtime() -> None:
    """
    Verify .pyi stub enum members match the importable runtime enum members.
    """
    stub_enums = _parse_stub_enum_variants(STUB_ROOT)
    runtime_enums = _collect_runtime_enum_variants(STUB_ROOT)

    mismatches: list[str] = []

    for name, runtime_members in sorted(runtime_enums.items()):
        stub_members = stub_enums.get(name)
        if stub_members is None:
            continue

        if set(runtime_members) != set(stub_members):
            runtime_only = set(runtime_members) - set(stub_members)
            stub_only = set(stub_members) - set(runtime_members)
            parts = [name]
            if runtime_only:
                parts.append(f"runtime only: {sorted(runtime_only)}")

            if stub_only:
                parts.append(f"stub only: {sorted(stub_only)}")
            mismatches.append(" | ".join(parts))

    assert not mismatches, "Stub/runtime enum member mismatches:\n" + "\n".join(
        f"  {m}" for m in mismatches
    )


def _collect_runtime_enum_variants(stub_root: Path) -> dict[str, list[str]]:
    result: dict[str, list[str]] = {}

    for module in _iter_public_runtime_modules(stub_root):
        for name in sorted(dir(module)):
            obj = getattr(module, name)
            if not (isinstance(obj, type) and hasattr(obj, "variants")):
                continue

            members = [member for member, value in vars(obj).items() if isinstance(value, obj)]
            if members:
                result[name] = members

    if not result:
        pytest.skip("No importable runtime enum modules available")

    return result


def _iter_public_runtime_modules(stub_root: Path) -> object:
    for stub_path in sorted(stub_root.rglob("__init__.pyi")):
        relative_package = stub_path.relative_to(stub_root).parent
        if any(part.startswith("_") for part in relative_package.parts):
            continue

        module_name = _module_name_from_stub_path(relative_package)
        try:
            yield importlib.import_module(module_name)
        except ImportError:
            continue


def _module_name_from_stub_path(relative_package: Path) -> str:
    if not relative_package.parts:
        return "nautilus_trader"

    return f"nautilus_trader.{'.'.join(relative_package.parts)}"
