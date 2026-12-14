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
Test Aperiodic's Python bindings with local fixtures.
"""

import asyncio
import json
import subprocess
import sys
from collections.abc import AsyncGenerator
from contextlib import asynccontextmanager
from decimal import Decimal
from urllib.parse import parse_qs
from urllib.parse import urlsplit

import pyarrow as pa
import pyarrow.parquet as pq
import pytest

from nautilus_trader.adapters.aperiodic import AperiodicAggregate
from nautilus_trader.adapters.aperiodic import AperiodicDataClientConfig
from nautilus_trader.adapters.aperiodic import AperiodicDataClientFactory
from nautilus_trader.adapters.aperiodic import AperiodicDataLoader
from nautilus_trader.adapters.aperiodic import AperiodicDataset
from nautilus_trader.adapters.aperiodic import AperiodicOhlcv
from nautilus_trader.adapters.aperiodic import AperiodicSeries
from nautilus_trader.backtest import BacktestEngine
from nautilus_trader.common import DataActor
from nautilus_trader.common import Environment
from nautilus_trader.config import BacktestEngineConfig
from nautilus_trader.live import LiveNode
from nautilus_trader.model import CustomData
from nautilus_trader.model import InstrumentId
from nautilus_trader.model import TraderId


def test_public_imports_without_api_key(monkeypatch: pytest.MonkeyPatch) -> None:
    """
    Import both module paths in a fresh interpreter without credentials.
    """
    monkeypatch.delenv("APERIODIC_API_KEY", raising=False)
    script = """
from nautilus_trader._libnautilus import aperiodic as runtime
from nautilus_trader.adapters import aperiodic as public

assert set(public.__all__) == {
    "AperiodicAggregate",
    "AperiodicChannel",
    "AperiodicDataClientConfig",
    "AperiodicDataClientFactory",
    "AperiodicDataLoader",
    "AperiodicDataset",
    "AperiodicFlow",
    "AperiodicOhlcv",
    "AperiodicRowSource",
    "AperiodicSeries",
}
for name in public.__all__:
    cls = getattr(public, name)
    assert cls is getattr(runtime, name)
    assert cls.__module__ == public.__name__
"""
    subprocess.run([sys.executable, "-c", script], check=True, timeout=10)


def test_config_defaults() -> None:
    """
    Expose the Rust defaults through the public config.
    """
    config = AperiodicDataClientConfig()

    assert config.base_url_http == "https://aperiodic.io/api/v1"
    assert config.base_url_ws == "wss://stream.aperiodic.io/v1/stream"
    assert config.base_url_http_binance is None
    assert config.publish_instrument is True


def test_live_node_builds_aperiodic_client() -> None:
    """
    Pass an Aperiodic factory and config through the live node builder.
    """
    config = AperiodicDataClientConfig(
        api_key="python-test-key",
        base_url_http="http://127.0.0.1:8001/api/v1",
        base_url_ws="ws://127.0.0.1:8002/v1/stream",
        base_url_http_binance="http://127.0.0.1:8003",
        publish_instrument=False,
    )

    factory = AperiodicDataClientFactory()
    trader_id = TraderId.from_str("TESTER-001")
    node = (
        LiveNode.builder("APERIODIC-PYTEST-001", trader_id, Environment.LIVE)
        .add_data_client(None, factory, config)
        .build()
    )

    assert config.base_url_http == "http://127.0.0.1:8001/api/v1"
    assert config.base_url_ws == "ws://127.0.0.1:8002/v1/stream"
    assert config.base_url_http_binance == "http://127.0.0.1:8003"
    assert config.publish_instrument is False
    assert factory.name() == "APERIODIC"
    assert node.trader_id == trader_id


@pytest.mark.asyncio
async def test_history_awaits_wrapped_ohlcv(monkeypatch: pytest.MonkeyPatch) -> None:
    """
    Return typed candle data and interval-close timestamps from an awaitable.
    """
    open_us = 1_785_542_400_000_000
    minute_us = 60_000_000
    close_ns = (open_us + minute_us) * 1_000
    next_close_ns = close_ns + minute_us * 1_000
    table = pa.table(
        {
            "time": pa.array([open_us, open_us + minute_us], type=pa.timestamp("us")),
            "open": [101.25, 105.25],
            "high": [103.5, 107.5],
            "low": [99.75, 104.5],
            "close": [102.125, 106.125],
            "volume": pa.array([9.25, 8.75], type=pa.float32()),
            "volume_notional": pa.array([938.5, 928.6], type=pa.float32()),
        },
    )
    with pa.BufferOutputStream() as sink:
        pq.write_table(table, sink, compression="zstd")
        parquet = sink.getvalue().to_pybytes()

    instrument_id = InstrumentId.from_str("BTCUSDT-PERP.BINANCE")
    dataset = AperiodicDataset.OHLCV

    async with aggregate_history_loader(monkeypatch, parquet, "200 OK") as loader:
        [wrapped] = await asyncio.wait_for(
            loader.request_history(dataset, instrument_id, close_ns, next_close_ns, limit=1),
            timeout=5,
        )

    assert isinstance(wrapped, CustomData)
    assert wrapped.data_type == dataset.data_type(instrument_id)
    assert wrapped.data_type.type_name == "AperiodicOhlcv"
    assert wrapped.data_type.identifier == "BTCUSDT-PERP.BINANCE"
    assert wrapped.data_type.metadata == {"interval": "1m", "timestamp_type": "true"}
    assert wrapped.ts_event == close_ns
    assert wrapped.ts_init == close_ns
    assert CustomData.from_json_bytes(wrapped.to_json_bytes()) == wrapped

    candle = wrapped.data
    rewrapped = CustomData(wrapped.data_type, candle)

    assert CustomData.from_json_bytes(rewrapped.to_json_bytes()) == wrapped
    assert isinstance(candle, AperiodicOhlcv)
    assert candle.instrument_id == instrument_id
    assert candle.open == Decimal("101.25")
    assert candle.high == Decimal("103.5")
    assert candle.low == Decimal("99.75")
    assert candle.close == Decimal("102.125")
    assert candle.volume == Decimal("9.25")
    assert candle.volume_notional == Decimal("938.5")
    assert candle.ts_event == close_ns
    assert candle.ts_init == close_ns

    observations = []

    class ReplayActor(DataActor):
        def on_start(self) -> None:
            self.subscribe_data(wrapped.data_type)
            self.clock.set_time_alert_ns("before-close", close_ns - 1)

        def on_time_event(self, event) -> None:
            observations.append((event.ts_event, self.cache.custom_data(wrapped.data_type)))

        def on_data(self, data: CustomData) -> None:
            observations.append((self.clock.timestamp_ns(), data))

    engine = BacktestEngine(BacktestEngineConfig(bypass_logging=True, run_analysis=False))
    try:
        engine.add_actor(ReplayActor())
        engine.add_data([wrapped])
        engine.run(start=open_us * 1_000, end=close_ns)
    finally:
        engine.dispose()

    assert observations == [(close_ns - 1, None), (close_ns, wrapped)]


@pytest.mark.asyncio
async def test_history_await_raises_for_reversed_bounds() -> None:
    """
    Raise the Rust range error when the request is awaited.
    """
    loader = AperiodicDataLoader(AperiodicDataClientConfig(api_key="python-test-key"))
    instrument_id = InstrumentId.from_str("BTCUSDT-PERP.BINANCE")
    request = loader.request_history(AperiodicDataset.FLOW, instrument_id, 2, 1)

    with pytest.raises(RuntimeError, match="Aperiodic history start exceeds end"):
        await asyncio.wait_for(request, timeout=5)


@pytest.mark.asyncio
async def test_history_reports_download_cause(monkeypatch: pytest.MonkeyPatch) -> None:
    """
    Preserve the HTTP failure and partition while redacting signed retrieval details.
    """
    instrument_id = InstrumentId.from_str("BTCUSDT-PERP.BINANCE")
    close_ns = 1_785_542_460_000_000_000

    async with aggregate_history_loader(
        monkeypatch,
        b"private-error-body",
        "403 Forbidden",
    ) as loader:
        with pytest.raises(RuntimeError) as error:
            await asyncio.wait_for(
                loader.request_history(AperiodicDataset.OHLCV, instrument_id, close_ns, close_ns),
                timeout=5,
            )

    assert str(error.value) == (
        "Failed to download Aperiodic history for 2026-08-01: Aperiodic history returned HTTP 403"
    )


@pytest.mark.asyncio
async def test_aggregate_history_preserves_provider_identity_and_types(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """
    Route a HIP-3 exchange-clock request and preserve exact price and null fields.
    """
    symbol = "perpetual-XYZ:TSLA-USDC:USDC"
    series = AperiodicSeries(AperiodicDataset.VTWAP, "hyperliquid-perps", symbol, "30s", "exchange")
    open_us = 1_785_542_400_000_000
    close_ns = (open_us + 30_000_000) * 1_000
    table = pa.table(
        {
            "time": pa.array([open_us], type=pa.timestamp("us")),
            "vwap": pa.array([101.125], type=pa.float64()),
            "twap": pa.array([None], type=pa.float64()),
        },
    )
    with pa.BufferOutputStream() as sink:
        pq.write_table(table, sink)
        parquet = sink.getvalue().to_pybytes()

    requests = []
    async with aggregate_history_loader(
        monkeypatch,
        parquet,
        "200 OK",
        dataset="vtwap",
        listing_requests=requests,
    ) as loader:
        [row] = await asyncio.wait_for(
            loader.request_series(series, close_ns, close_ns),
            timeout=5,
        )

    assert requests == [
        {
            "exchange": ["hyperliquid-perps"],
            "symbol": [symbol],
            "interval": ["30s"],
            "timestamp": ["exchange"],
            "start_date": ["2026-08-01"],
            "end_date": ["2026-08-01"],
        },
    ]
    assert row.data_type == series.data_type()
    assert row.data_type.identifier == "xyz:TSLA-USD-PERP.HYPERLIQUID"
    assert type(row.data) is AperiodicAggregate
    assert row.data.instrument_id == InstrumentId.from_str("xyz:TSLA-USD-PERP.HYPERLIQUID")
    assert (row.data.ts_open, row.ts_event, row.ts_init) == (open_us * 1_000, close_ns, close_ns)
    assert row.data.fields == {"vwap": Decimal("101.125"), "twap": None}


@asynccontextmanager
async def aggregate_history_loader(
    monkeypatch: pytest.MonkeyPatch,
    object_body: bytes,
    object_status: str,
    *,
    dataset: str = "ohlcv",
    listing_requests: list[dict[str, list[str]]] | None = None,
) -> AsyncGenerator[AperiodicDataLoader]:
    """
    Serve a local aggregate listing that points to a signed object URL.
    """
    monkeypatch.setenv("NO_PROXY", "127.0.0.1")
    monkeypatch.setenv("no_proxy", "127.0.0.1")

    async def respond(reader: asyncio.StreamReader, writer: asyncio.StreamWriter) -> None:
        try:
            request = await reader.readuntil(b"\r\n\r\n")
            status = "200 OK"

            if request.startswith(f"GET /api/v1/data/{dataset}?".encode()):
                if listing_requests is not None:
                    target = urlsplit(request.split()[1].decode("ascii"))
                    listing_requests.append(parse_qs(target.query))
                body = json.dumps(
                    {
                        "files": [
                            {
                                "year": 2026,
                                "month": 8,
                                "day": 1,
                                "url": f"{origin}/candle.parquet?sig=fixture-signature",
                            },
                        ],
                        "expires_at": "2099-01-01T00:00:00Z",
                    },
                ).encode()
            elif request.startswith(b"GET /candle.parquet?sig=fixture-signature HTTP/"):
                status, body = object_status, object_body
            else:
                status, body = "404 Not Found", b""

            writer.write(
                f"HTTP/1.1 {status}\r\nContent-Length: {len(body)}\r\nConnection: close\r\n\r\n".encode()
                + body,
            )
            await writer.drain()
        finally:
            writer.close()
            await writer.wait_closed()

    server = await asyncio.start_server(respond, "127.0.0.1", 0)

    async with server:
        origin = f"http://127.0.0.1:{server.sockets[0].getsockname()[1]}"

        yield AperiodicDataLoader(
            AperiodicDataClientConfig(
                api_key="python-test-key",
                base_url_http=f"{origin}/api/v1",
            ),
        )
