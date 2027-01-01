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
Test public module names behavior.
"""

from __future__ import annotations

import ast
import importlib
import importlib.util
import inspect
import pkgutil
import sys
from pathlib import Path
from types import ModuleType

import pytest


PYTHON_ROOT = Path(__file__).resolve().parents[2]


@pytest.fixture(scope="module")
def runtime_exports() -> dict[str, dict[str, object]]:
    """
    Discover public facade exports independently of the generated stubs.
    """
    package = importlib.import_module("nautilus_trader")
    adapters = importlib.import_module("nautilus_trader.adapters")
    native_prefix = "nautilus_trader._libnautilus"

    facades = [
        package,
        *(
            importlib.import_module(info.name)
            for parent in (package, adapters)
            for info in pkgutil.iter_modules(parent.__path__, parent.__name__ + ".")
            if info.ispkg and not info.name.rsplit(".", 1)[-1].startswith("_")
        ),
    ]

    binding_ids = {
        id(obj)
        for name, native_module in sys.modules.copy().items()
        if native_module is not None
        and (name == native_prefix or name.startswith(native_prefix + "."))
        for obj in vars(native_module).values()
        if inspect.isclass(obj) or inspect.isbuiltin(obj)
    }

    exports = {}

    for module in facades:
        runtime_all = getattr(module, "__all__", None)
        if runtime_all is None:
            declared_names = _implicit_facade_exports(module, native_prefix)
            bindings = {
                name: obj
                for name, obj in vars(module).items()
                if name in declared_names or (not name.startswith("_") and id(obj) in binding_ids)
            }
        else:
            bindings = {name: getattr(module, name) for name in runtime_all}

        exports[module.__name__] = bindings

    return exports


def _implicit_facade_exports(module: ModuleType, native_prefix: str) -> set[str]:
    tree = ast.parse(Path(module.__file__).read_text(encoding="utf-8"))
    names = set()

    for node in tree.body:
        if isinstance(node, ast.AnnAssign) and isinstance(node.target, ast.Name):
            name = node.target.id
            if not name.startswith("_") or name == "__version__":
                names.add(name)
        elif isinstance(node, ast.ImportFrom):
            names.update(alias.name for alias in node.names if alias.asname == alias.name)
            source = node.module or ""
            if (source == native_prefix or source.startswith(native_prefix + ".")) and any(
                alias.name == "*" for alias in node.names
            ):
                native = vars(sys.modules[source])
                names.update(
                    name
                    for name, value in vars(module).items()
                    if name.isupper() and name in native and native[name] is value
                )

    return names


def test_public_binding_modules_discovered(runtime_exports: dict[str, dict[str, object]]) -> None:
    """
    Require classes, functions, re-exports, and wheel-only bindings in the inventory.
    """
    expected = {
        "nautilus_trader.adapters.blockchain": {
            "BlockchainDataClientConfig",
            "BlockchainDataClientFactory",
            "DexPoolFilters",
        },
        "nautilus_trader.adapters.coinapi": {"CoinApiDataLoader"},
        "nautilus_trader.adapters.interactive_brokers": {"DockerizedIBGateway"},
        "nautilus_trader.config": {"StrategyConfig"},
        "nautilus_trader.model": {
            "AmmType",
            "Blockchain",
            "Chain",
            "Dex",
            "DexType",
            "SignificantFiguresTickScheme",
        },
        "nautilus_trader.trading": {"fx_next_start"},
    }

    for module_name, names in expected.items():
        assert names <= runtime_exports[module_name].keys()

    assert (
        runtime_exports["nautilus_trader.config"]["StrategyConfig"]
        is runtime_exports["nautilus_trader.trading"]["StrategyConfig"]
    )


def test_public_binding_exports_and_class_owners(
    runtime_exports: dict[str, dict[str, object]],
) -> None:
    """
    Check each runtime binding import and require definitions in their owning modules.
    """
    mismatches = [
        mismatch
        for module_name, bindings in runtime_exports.items()
        for mismatch in _module_export_mismatches(PYTHON_ROOT, module_name, bindings)
    ]

    baseline = Path(__file__).with_name("stub_export_baseline.txt")
    assert sorted(mismatches) == baseline.read_text(encoding="utf-8").splitlines()


@pytest.mark.parametrize(
    ("module_name", "name"),
    [
        ("nautilus_trader.analysis", "create_equity_curve"),
        ("nautilus_trader.core", "NANOSECONDS_IN_SECOND"),
        ("nautilus_trader", "__version__"),
    ],
)
def test_public_export_check_detects_omitted_implicit_export(
    runtime_exports: dict[str, dict[str, object]],
    module_name: str,
    name: str,
) -> None:
    """
    Detect a missing export whose stub declaration and export entry are both absent.
    """
    bindings = {name: runtime_exports[module_name][name]}

    assert _export_mismatches(module_name, bindings, _read_module_stub(module_name)) == []
    assert _export_mismatches(module_name, bindings, ast.parse("__all__ = []")) == [
        f"{module_name}.{name}: missing from the stub",
    ]


def test_public_export_check_detects_missing_stub(
    tmp_path: Path,
    runtime_exports: dict[str, dict[str, object]],
) -> None:
    """
    Report the runtime export even when its package stub is absent.
    """
    module = "nautilus_trader.adapters.interactive_brokers"
    bindings = {"DockerizedIBGateway": runtime_exports[module]["DockerizedIBGateway"]}

    assert _module_export_mismatches(PYTHON_ROOT, module, bindings) == []
    assert _module_export_mismatches(tmp_path, module, bindings) == [
        f"{module}.DockerizedIBGateway: missing package stub",
    ]


def test_model_fixed_precision_export() -> None:
    """
    Match the native wheel constant and its public stub annotation.
    """
    model = importlib.import_module("nautilus_trader.model")
    stub = _read_module_stub(model.__name__)
    annotations = {
        node.target.id: ast.unparse(node.annotation)
        for node in stub.body
        if isinstance(node, ast.AnnAssign) and isinstance(node.target, ast.Name)
    }
    precision = model.FIXED_PRECISION
    expected_precision = 16 if model.HIGH_PRECISION else 9

    assert type(precision) is int
    assert precision == expected_precision
    assert annotations["FIXED_PRECISION"] == "int"
    assert "FIXED_PRECISION" in _stub_all(stub)


def test_live_portfolio_config_reexport() -> None:
    """
    Keep the live alias and the defining portfolio module.
    """
    live = importlib.import_module("nautilus_trader.live")
    portfolio = importlib.import_module("nautilus_trader.portfolio")
    stub = _read_module_stub(live.__name__)

    assert live.PortfolioConfig is portfolio.PortfolioConfig
    assert live.PortfolioConfig.__module__ == portfolio.__name__
    assert _stub_reexports(live.__name__, stub, _stub_all(stub))["PortfolioConfig"] == (
        portfolio.__name__,
        "PortfolioConfig",
    )


def test_public_binding_check_detects_missing_function(
    runtime_exports: dict[str, dict[str, object]],
) -> None:
    """
    Detect an omitted function using the runtime inventory.
    """
    module_name = "nautilus_trader.trading"
    stub = _read_module_stub(module_name)
    bindings = {"fx_next_start": runtime_exports[module_name]["fx_next_start"]}

    assert _export_mismatches(module_name, bindings, stub) == []

    stub.body = [
        node
        for node in stub.body
        if not (isinstance(node, ast.FunctionDef) and node.name == "fx_next_start")
    ]

    assert _export_mismatches(module_name, bindings, stub) == [
        "nautilus_trader.trading.fx_next_start: in stub __all__ without a declaration",
    ]


def test_public_export_check_detects_missing_constant(
    runtime_exports: dict[str, dict[str, object]],
) -> None:
    """
    Detect an omitted constant that is still listed in the stub export list.
    """
    module_name = "nautilus_trader.adapters.coinapi"
    stub = _read_module_stub(module_name)
    bindings = runtime_exports[module_name]

    assert _export_mismatches(module_name, bindings, stub) == []

    stub.body = [
        node
        for node in stub.body
        if not (
            isinstance(node, ast.AnnAssign)
            and isinstance(node.target, ast.Name)
            and node.target.id == "COINAPI_CLIENT_ID"
        )
    ]

    assert _export_mismatches(module_name, bindings, stub) == [
        f"{module_name}.COINAPI_CLIENT_ID: in stub __all__ without a declaration",
    ]


def test_public_export_check_detects_missing_adapter_module(
    runtime_exports: dict[str, dict[str, object]],
) -> None:
    """
    Detect a missing adapter import still listed in the stub's __all__.
    """
    module_name = "nautilus_trader.adapters"
    stub = _read_module_stub(module_name)
    bindings = runtime_exports[module_name]

    assert _export_mismatches(module_name, bindings, stub) == []

    stub.body = [
        node
        for node in stub.body
        if not (
            isinstance(node, ast.ImportFrom)
            and node.module is None
            and node.level == 1
            and any(alias.name == "coinapi" for alias in node.names)
        )
    ]

    assert _export_mismatches(module_name, bindings, stub) == [
        f"{module_name}.coinapi: in stub __all__ without a declaration",
    ]


def _module_export_mismatches(
    root: Path,
    module_name: str,
    bindings: dict[str, object],
) -> list[str]:
    path = root.joinpath(*module_name.split("."), "__init__.pyi")
    if not path.is_file():
        return [f"{module_name}.{name}: missing package stub" for name in sorted(bindings)] or [
            f"{module_name}: missing package stub",
        ]

    stub = _read_module_stub(module_name, root)
    module = importlib.import_module(module_name)
    runtime_all = getattr(module, "__all__", None)
    mismatches = _export_mismatches(module_name, bindings, stub)
    if runtime_all is not None and _stub_all(stub) != set(runtime_all):
        mismatches.append(f"{module_name}: stub __all__ differs")

    for node in stub.body:
        if isinstance(node, ast.ClassDef):
            obj = getattr(module, node.name, None)
            owner = getattr(obj, "__module__", None)
            if not isinstance(obj, type) or owner != module_name:
                mismatches.append(f"{module_name}.{node.name}: runtime class owner {owner!r}")

    return mismatches


def _read_module_stub(module_name: str, root: Path = PYTHON_ROOT) -> ast.Module:
    path = root.joinpath(*module_name.split("."), "__init__.pyi")
    return ast.parse(path.read_text(encoding="utf-8"), filename=str(path))


def _export_mismatches(
    module_name: str,
    bindings: dict[str, object],
    stub: ast.Module,
) -> list[str]:
    definitions = {
        node.name: node
        for node in stub.body
        if isinstance(node, (ast.ClassDef, ast.FunctionDef, ast.AsyncFunctionDef))
    }
    explicit_names = _stub_all(stub)
    reexports = _stub_reexports(module_name, stub, explicit_names or set())
    values = _stub_value_names(stub)
    runtime = importlib.import_module(module_name)
    mismatches = [
        f"{module_name}.{name}: stub export missing from the runtime"
        for name in (explicit_names or set()) | reexports.keys()
        if not hasattr(runtime, name)
    ]

    if explicit_names is not None:
        missing = explicit_names - definitions.keys() - reexports.keys() - values
        mismatches.extend(
            f"{module_name}.{name}: in stub __all__ without a declaration"
            for name in sorted(missing - bindings.keys())
        )

    for name, obj in sorted(bindings.items()):
        label = f"{module_name}.{name}"
        if isinstance(obj, type) and obj.__module__ == module_name and name == obj.__name__:
            if not isinstance(definitions.get(name), ast.ClassDef):
                mismatches.append(f"{label}: missing class definition in the owning stub")
                continue
        elif name not in definitions and name not in reexports and name not in values:
            if explicit_names is not None and name in explicit_names:
                mismatches.append(f"{label}: in stub __all__ without a declaration")
            else:
                mismatches.append(f"{label}: missing from the stub")
            continue

        if (
            explicit_names is not None
            and name not in explicit_names
            and (not name.startswith("_") or name in (getattr(runtime, "__all__", None) or ()))
        ):
            mismatches.append(f"{label}: missing from stub __all__")

        if name in reexports:
            source, original_name = reexports[name]
            mismatch = _reexport_mismatch(module_name, name, obj, source, original_name)
            if mismatch:
                mismatches.append(mismatch)

    return mismatches


def _stub_value_names(stub: ast.Module) -> set[str]:
    names: set[str] = set()

    for node in stub.body:
        if isinstance(node, ast.AnnAssign) and isinstance(node.target, ast.Name):
            names.add(node.target.id)
        elif isinstance(node, ast.Assign):
            names.update(target.id for target in node.targets if isinstance(target, ast.Name))
        elif isinstance(node, ast.Import):
            names.update(alias.asname or alias.name.split(".")[0] for alias in node.names)

    return names


def _reexport_mismatch(
    module_name: str,
    name: str,
    obj: object,
    source: str,
    original_name: str,
) -> str:
    label = f"{module_name}.{name}"
    if source == module_name:
        return f"{label}: re-export imports from its own stub"

    imported = getattr(importlib.import_module(source), original_name, None)
    if imported is not obj:
        return f"{label}: re-export resolves to a different runtime object"

    if isinstance(obj, type) and source != obj.__module__:
        return f"{label}: class re-export must import from {obj.__module__}"

    if source == "nautilus_trader._libnautilus" or source.startswith(
        "nautilus_trader._libnautilus.",
    ):
        return f"{label}: re-export imports from the private extension"

    return ""


def _stub_all(stub: ast.Module) -> set[str] | None:
    for node in stub.body:
        if isinstance(node, ast.Assign) and any(
            isinstance(target, ast.Name) and target.id == "__all__" for target in node.targets
        ):
            names = ast.literal_eval(node.value)
            return set(names)

    return None


def _stub_reexports(
    module_name: str,
    stub: ast.Module,
    explicit_names: set[str],
) -> dict[str, tuple[str, str]]:
    reexports = {}

    for node in stub.body:
        if not isinstance(node, ast.ImportFrom):
            continue

        for alias in node.names:
            name = alias.asname or alias.name

            if name == "*" or (alias.asname != alias.name and name not in explicit_names):
                continue

            source = "." * node.level + (node.module or "")
            reexports[name] = (importlib.util.resolve_name(source, module_name), alias.name)

    return reexports
