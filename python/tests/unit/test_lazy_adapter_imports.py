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
Test deferred Python adapter module initialization and startup custom-data codecs.
"""

from __future__ import annotations

import json
import subprocess
import sys
from decimal import Decimal
from pathlib import Path
from typing import Any


def _run_fresh_python(code: str, *args: str) -> dict[str, Any]:
    result = subprocess.run(
        [sys.executable, "-c", code, *args],
        capture_output=True,
        check=True,
        encoding="utf-8",
        text=True,
    )
    return json.loads(result.stdout)


EXPECTED_CORE_MODULES = frozenset(
    {
        "analysis",
        "backtest",
        "common",
        "core",
        "data",
        "execution",
        "indicators",
        "infrastructure",
        "live",
        "model",
        "network",
        "persistence",
        "portfolio",
        "risk",
        "serialization",
        "testkit",
        "trading",
    },
)

EXPECTED_STANDARD_ADAPTER_MODULES = frozenset(
    {
        "aperiodic",
        "architect_ax",
        "betfair",
        "binance",
        "bybit",
        "coinapi",
        "coinbase",
        "databento",
        "deribit",
        "derive",
        "dydx",
        "finfeed",
        "gridnews",
        "hyperliquid",
        "interactive_brokers",
        "kalshi",
        "kraken",
        "lighter",
        "okx",
        "polymarket",
        "sandbox",
        "tardis",
    },
)


def test_import_nautilus_trader_leaves_adapters_uninitialized() -> None:
    """
    Importing `nautilus_trader` and `nautilus_trader.model` keeps all adapters lazy.
    """
    data = _run_fresh_python(
        """
import json
import sys
import types
import nautilus_trader
import nautilus_trader.model as model
from nautilus_trader import _libnautilus

eager_subs = sorted(
    name for name, value in vars(_libnautilus).items()
    if isinstance(value, types.ModuleType)
)
sys_subs = sorted(
    name.removeprefix("nautilus_trader._libnautilus.")
    for name in sys.modules
    if name.startswith("nautilus_trader._libnautilus.")
)
lazy = sorted(_libnautilus._lazy_adapter_modules)
pkg_lazy_loaded = sorted(set(lazy) & vars(nautilus_trader).keys())
has_defi = all(hasattr(model, name) for name in ("Blockchain", "Chain", "Dex", "DexType"))

print(json.dumps({
    "eager_subs": eager_subs,
    "sys_subs": sys_subs,
    "lazy": lazy,
    "pkg_lazy_loaded": pkg_lazy_loaded,
    "has_defi": has_defi,
}))
""",
    )

    expected_lazy = set(EXPECTED_STANDARD_ADAPTER_MODULES)
    if data["has_defi"]:
        expected_lazy.add("blockchain")

    assert set(data["eager_subs"]) == EXPECTED_CORE_MODULES
    assert set(data["sys_subs"]) == EXPECTED_CORE_MODULES
    assert set(data["lazy"]) == expected_lazy
    assert data["pkg_lazy_loaded"] == []


def test_top_level_alias_initializes_only_requested_adapter_and_reuses_module() -> None:
    """
    Accessing `nautilus_trader.binance` initializes only Binance and caches the module.
    """
    data = _run_fresh_python(
        """
import importlib
import json
import sys
import nautilus_trader
from nautilus_trader import _libnautilus

lazy = set(_libnautilus._lazy_adapter_modules)
first = nautilus_trader.binance
second = nautilus_trader.binance
from nautilus_trader import binance as imported_alias
adapter_pkg = importlib.import_module("nautilus_trader.adapters.binance")

lib_loaded = sorted(lazy & vars(_libnautilus).keys())
pkg_loaded = sorted(lazy & vars(nautilus_trader).keys())
sys_loaded = sorted(
    name for name in lazy
    if f"nautilus_trader._libnautilus.{name}" in sys.modules
)

print(json.dumps({
    "lib_loaded": lib_loaded,
    "pkg_loaded": pkg_loaded,
    "sys_loaded": sys_loaded,
    "same_alias": first is second is imported_alias,
    "same_native": first is _libnautilus.binance is sys.modules["nautilus_trader._libnautilus.binance"],
    "name": first.__name__,
    "same_class": adapter_pkg.BinanceBar is first.BinanceBar,
}))
""",
    )

    assert data["lib_loaded"] == ["binance"]
    assert data["pkg_loaded"] == ["binance"]
    assert data["sys_loaded"] == ["binance"]
    assert data["same_alias"] is True
    assert data["same_native"] is True
    assert data["name"] == "binance"
    assert data["same_class"] is True


def test_adapter_package_import_initializes_only_requested_adapter_and_reuses_on_reload() -> None:
    """
    Import an adapter package lazily and reuse the module across reload and re-import.
    """
    data = _run_fresh_python(
        """
import importlib
import json
import sys
import nautilus_trader
import nautilus_trader.adapters.binance as binance_pkg
from nautilus_trader import _libnautilus

lazy = set(_libnautilus._lazy_adapter_modules)
native_first = sys.modules["nautilus_trader._libnautilus.binance"]
alias = nautilus_trader.binance
reloaded = importlib.reload(native_first)

del sys.modules["nautilus_trader._libnautilus.binance"]
delattr(_libnautilus, "binance")
reimported = importlib.import_module("nautilus_trader._libnautilus.binance")

lib_loaded = sorted(lazy & vars(_libnautilus).keys())
sys_loaded = sorted(
    name for name in lazy
    if f"nautilus_trader._libnautilus.{name}" in sys.modules
)

print(json.dumps({
    "lib_loaded": lib_loaded,
    "sys_loaded": sys_loaded,
    "same_alias": alias is native_first,
    "same_reloaded": reloaded is native_first,
    "same_reimported": reimported is native_first is _libnautilus.binance,
    "same_class": binance_pkg.BinanceBar is reimported.BinanceBar,
}))
""",
    )

    assert data["lib_loaded"] == ["binance"]
    assert data["sys_loaded"] == ["binance"]
    assert data["same_alias"] is True
    assert data["same_reloaded"] is True
    assert data["same_reimported"] is True
    assert data["same_class"] is True


def test_direct_libnautilus_import_and_unknown_attributes() -> None:
    """
    Direct `_libnautilus` adapter imports stay isolated and unknown names fail cleanly.
    """
    data = _run_fresh_python(
        """
import importlib
import json
import sys
import nautilus_trader
from nautilus_trader import _libnautilus
from nautilus_trader._libnautilus import finfeed

lazy = set(_libnautilus._lazy_adapter_modules)
errors = {}

for label, fn in [
    ("pkg_attr", lambda: getattr(nautilus_trader, "nonexistent_adapter")),
    ("lib_attr", lambda: getattr(_libnautilus, "nonexistent_adapter")),
    ("missing_mod", lambda: importlib.import_module("nautilus_trader._libnautilus.nonexistent_adapter")),
    ("nested_mod", lambda: importlib.import_module("nautilus_trader._libnautilus.finfeed.nested")),
]:
    try:
        fn()
    except Exception as e:
        errors[label] = type(e).__name__

lib_loaded = sorted(lazy & vars(_libnautilus).keys())
sys_loaded = sorted(
    name for name in lazy
    if f"nautilus_trader._libnautilus.{name}" in sys.modules
)

print(json.dumps({
    "finfeed_name": finfeed.__name__,
    "same_ref": finfeed is _libnautilus.finfeed is sys.modules["nautilus_trader._libnautilus.finfeed"],
    "lib_loaded": lib_loaded,
    "sys_loaded": sys_loaded,
    "errors": errors,
}))
""",
    )

    assert data["finfeed_name"] == "finfeed"
    assert data["same_ref"] is True
    assert data["lib_loaded"] == ["finfeed"]
    assert data["sys_loaded"] == ["finfeed"]
    assert data["errors"] == {
        "pkg_attr": "AttributeError",
        "lib_attr": "AttributeError",
        "missing_mod": "ModuleNotFoundError",
        "nested_mod": "ModuleNotFoundError",
    }


def test_catalog_reads_databento_and_binance_custom_data_before_adapter_import(
    tmp_path: Path,
) -> None:
    """
    Decode Databento imbalance/statistics and Binance bars before adapter imports.
    """
    _run_fresh_python(
        """
import json
import sys
from nautilus_trader.model import CustomData
from nautilus_trader.persistence import ParquetDataCatalog

catalog = ParquetDataCatalog(sys.argv[1])

imbalance_payload = {
    "type": "DatabentoImbalance",
    "data_type": {
        "type_name": "DatabentoImbalance",
        "metadata": {},
        "identifier": "AAPL.XNAS",
    },
    "payload": {
        "instrument_id": "AAPL.XNAS",
        "ref_price": "100.50",
        "cont_book_clr_price": "100.45",
        "auct_interest_clr_price": "100.55",
        "paired_qty": "1000",
        "total_imbalance_qty": "500",
        "side": "BUY",
        "significant_imbalance": ord("Y"),
        "ts_event": 1_000_000_000,
        "ts_recv": 1_000_000_001,
        "ts_init": 1_000_000_002,
    },
}
stats_payload = {
    "type": "DatabentoStatistics",
    "data_type": {
        "type_name": "DatabentoStatistics",
        "metadata": {},
        "identifier": "ESM4.GLBX",
    },
    "payload": {
        "instrument_id": "ESM4.GLBX",
        "stat_type": "OPENING_PRICE",
        "update_action": "ADDED",
        "price": "5000.50",
        "quantity": "100",
        "channel_id": 1,
        "stat_flags": 0,
        "sequence": 42,
        "ts_ref": 1_000_000_000,
        "ts_in_delta": 500,
        "ts_event": 2_000_000_000,
        "ts_recv": 2_000_000_001,
        "ts_init": 2_000_000_002,
    },
}
binance_bar_payload = {
    "type": "BinanceBar",
    "data_type": {
        "type_name": "BinanceBar",
        "metadata": {},
        "identifier": "BTCUSDT.BINANCE-1-MINUTE-LAST-EXTERNAL",
    },
    "payload": {
        "bar_type": "BTCUSDT.BINANCE-1-MINUTE-LAST-EXTERNAL",
        "open": "50000.00",
        "high": "50100.00",
        "low": "49900.00",
        "close": "50050.00",
        "volume": "12.500",
        "quote_volume": "625625.00",
        "count": 150,
        "taker_buy_base_volume": "7.250",
        "taker_buy_quote_volume": "362875.00",
        "ts_event": 3_000_000_000,
        "ts_init": 3_000_000_001,
    },
}

imbalance = CustomData.from_json_bytes(json.dumps(imbalance_payload).encode())
statistics = CustomData.from_json_bytes(json.dumps(stats_payload).encode())
binance_bar = CustomData.from_json_bytes(json.dumps(binance_bar_payload).encode())
catalog.write_custom_data([imbalance])
catalog.write_custom_data([statistics])
catalog.write_custom_data([binance_bar])

print(json.dumps({"written": True}))
""",
        str(tmp_path),
    )

    read_data = _run_fresh_python(
        """
import json
import sys
import nautilus_trader
from nautilus_trader import _libnautilus
from nautilus_trader.model import NautilusDataType
from nautilus_trader.model import custom_data_backend_kind
from nautilus_trader.persistence import ParquetDataCatalog

catalog = ParquetDataCatalog(sys.argv[1])

before_loaded = sorted(
    name for name in ("binance", "databento")
    if name in vars(_libnautilus) or f"nautilus_trader._libnautilus.{name}" in sys.modules
)

[imb_item] = catalog.query_custom_data(
    NautilusDataType.Custom("DatabentoImbalance"),
    identifiers=["AAPL.XNAS"],
)
[stat_item] = catalog.query_custom_data(
    NautilusDataType.Custom("DatabentoStatistics"),
    identifiers=["ESM4.GLBX"],
)
[bar_item] = catalog.query_custom_data(
    NautilusDataType.Custom("BinanceBar"),
    identifiers=["BTCUSDT.BINANCE-1-MINUTE-LAST-EXTERNAL"],
)

imb = imb_item.data
stat = stat_item.data
bar = bar_item.data

after_read_loaded = sorted(
    name for name in ("binance", "databento")
    if name in vars(_libnautilus) or f"nautilus_trader._libnautilus.{name}" in sys.modules
)

from nautilus_trader.adapters.binance import BinanceBar
from nautilus_trader.adapters.databento import DatabentoImbalance
from nautilus_trader.adapters.databento import DatabentoStatistics

print(json.dumps({
    "before_loaded": before_loaded,
    "after_read_loaded": after_read_loaded,
    "backends": [
        custom_data_backend_kind(imb_item),
        custom_data_backend_kind(stat_item),
        custom_data_backend_kind(bar_item),
    ],
    "imb_type": f"{type(imb).__module__}.{type(imb).__name__}",
    "imb_instrument": str(imb.instrument_id),
    "imb_ref_price": str(imb.ref_price),
    "imb_paired_qty": str(imb.paired_qty),
    "imb_ts_init": imb.ts_init,
    "stat_type": f"{type(stat).__module__}.{type(stat).__name__}",
    "stat_instrument": str(stat.instrument_id),
    "stat_price": str(stat.price),
    "stat_sequence": stat.sequence,
    "stat_ts_init": stat.ts_init,
    "bar_type": f"{type(bar).__module__}.{type(bar).__name__}",
    "bar_close": str(bar.close),
    "bar_quote_volume": str(bar.quote_volume),
    "bar_count": bar.count,
    "bar_ts_init": bar.ts_init,
    "isinstance_checks": [
        isinstance(imb, DatabentoImbalance),
        isinstance(stat, DatabentoStatistics),
        isinstance(bar, BinanceBar),
    ],
}))
""",
        str(tmp_path),
    )

    assert read_data["before_loaded"] == []
    assert read_data["after_read_loaded"] == []
    assert read_data["backends"] == ["native", "native", "native"]
    assert read_data["imb_type"] == "nautilus_trader.adapters.databento.DatabentoImbalance"
    assert read_data["imb_instrument"] == "AAPL.XNAS"
    assert read_data["imb_ref_price"] == "100.50"
    assert read_data["imb_paired_qty"] == "1000"
    assert read_data["imb_ts_init"] == 1_000_000_002
    assert read_data["stat_type"] == "nautilus_trader.adapters.databento.DatabentoStatistics"
    assert read_data["stat_instrument"] == "ESM4.GLBX"
    assert read_data["stat_price"] == "5000.50"
    assert read_data["stat_sequence"] == 42
    assert read_data["stat_ts_init"] == 2_000_000_002
    assert read_data["bar_type"] == "nautilus_trader.adapters.binance.BinanceBar"
    assert read_data["bar_close"] == "50050.00"
    assert Decimal(read_data["bar_quote_volume"]) == Decimal("625625.00")
    assert read_data["bar_count"] == 150
    assert read_data["bar_ts_init"] == 3_000_000_001
    assert read_data["isinstance_checks"] == [True, True, True]


def test_eager_py_extractor_rewraps_gridnews_natively_before_adapter_import() -> None:
    """
    Rewrap a decoded `GridNewsEvent` natively via the startup extractor before import.
    """
    data = _run_fresh_python(
        """
import json
import sys
import nautilus_trader
from nautilus_trader import _libnautilus
from nautilus_trader.model import CustomData
from nautilus_trader.model import custom_data_backend_kind

payload = {
    "type": "GridNewsEvent",
    "data_type": {
        "type_name": "GridNewsEvent",
        "metadata": {},
        "identifier": "NEWS-1",
    },
    "payload": {
        "id": "article-1",
        "kind": "press_release",
        "title": "Test headline",
        "description": "Test summary",
        "source_url": "https://example.com/article-1",
        "source": {"id": "wire", "name": "Wire"},
        "symbols": ["AAPL"],
        "published_at": 1_000_000_000,
        "published_at_basis": "publisher",
        "detected_at": 1_000_000_001,
        "cataloged_at": 1_000_000_002,
        "ts_event": 1_000_000_000,
        "ts_init": 1_000_000_003,
    },
}

decoded = CustomData.from_json_bytes(json.dumps(payload).encode())
event = decoded.data
rewrapped = CustomData(decoded.data_type, event)

loaded_before_import = (
    "gridnews" in vars(_libnautilus)
    or "nautilus_trader._libnautilus.gridnews" in sys.modules
)

from nautilus_trader.adapters.gridnews import GridNewsEvent

print(json.dumps({
    "loaded_before_import": loaded_before_import,
    "decoded_backend": custom_data_backend_kind(decoded),
    "rewrapped_backend": custom_data_backend_kind(rewrapped),
    "equal": rewrapped == decoded,
    "event_id": event.id,
    "isinstance_event": isinstance(event, GridNewsEvent),
}))
""",
    )

    assert data["loaded_before_import"] is False
    assert data["decoded_backend"] == "native"
    assert data["rewrapped_backend"] == "native"
    assert data["equal"] is True
    assert data["event_id"] == "article-1"
    assert data["isinstance_event"] is True
