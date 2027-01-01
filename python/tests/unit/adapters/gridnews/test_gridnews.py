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
Tests for GridNews at the Python live node boundary.
"""

import asyncio
import base64
import hashlib
import json
from datetime import datetime
from pathlib import Path
from urllib.parse import parse_qs
from urllib.parse import urlsplit

import pytest

from nautilus_trader._libnautilus import gridnews as runtime
from nautilus_trader.adapters import gridnews
from nautilus_trader.adapters.gridnews import GridNewsDataClientConfig
from nautilus_trader.adapters.gridnews import GridNewsDataClientFactory
from nautilus_trader.adapters.gridnews import GridNewsEvent
from nautilus_trader.adapters.gridnews import GridNewsSource
from nautilus_trader.backtest import BacktestEngine
from nautilus_trader.backtest import BacktestEngineConfig
from nautilus_trader.common import DataActor
from nautilus_trader.common import DataResponse
from nautilus_trader.common import Environment
from nautilus_trader.live import LiveNode
from nautilus_trader.model import ClientId
from nautilus_trader.model import CustomData
from nautilus_trader.model import DataType
from nautilus_trader.model import NautilusDataType
from nautilus_trader.model import TraderId
from nautilus_trader.model import custom_data_backend_kind
from nautilus_trader.persistence import ParquetDataCatalog


def test_public_imports_and_defaults() -> None:
    """
    Expose native GridNews classes and optional endpoint overrides.
    """
    assert set(gridnews.__all__) == {
        "GridNewsDataClientConfig",
        "GridNewsDataClientFactory",
        "GridNewsEvent",
        "GridNewsSource",
    }

    for name in gridnews.__all__:
        cls = getattr(gridnews, name)
        assert cls is getattr(runtime, name)
        assert cls.__module__ == gridnews.__name__

    config = GridNewsDataClientConfig()
    assert config.base_url_http is None
    assert config.base_url_ws is None
    assert config.max_requests_per_second is None
    assert not hasattr(config, "api_key")


@pytest.mark.asyncio
async def test_live_node_extracts_gridnews_history(monkeypatch: pytest.MonkeyPatch) -> None:
    """
    Route history through the Rust client and receive typed results and failures.
    """
    monkeypatch.delenv("GRIDNEWS_API_KEY", raising=False)
    monkeypatch.setenv("NO_PROXY", "127.0.0.1")
    monkeypatch.setenv("no_proxy", "127.0.0.1")
    client_id = ClientId("GRIDNEWS-HISTORY")
    data_type = DataType(GridNewsEvent.__name__)
    start = "2026-11-19T15:00:00Z"
    end = "2026-11-19T16:00:00Z"
    params = {"keyword": "assembly lines", "symbols": "OSPY,MSFT", "skip_catalog_data": True}
    published_at = 1_795_101_000_500_000_000
    detected_at = 1_795_100_965_600_000_000
    cataloged_at = 1_795_100_966_800_000_000

    article = {
        "id": "pr-8db31",
        "event": "press_release",
        "title": "Osprey Robotics opens a second assembly plant",
        "description": "The new site adds two assembly lines.",
        "sourceUrl": "https://wire.example/releases/osprey",
        "source": {"id": "industry-wire", "name": "Industry Wire"},
        "symbols": ["OSPY", "MSFT"],
        "timestamp": {
            "publishedAt": "2026-11-19T15:10:00.500Z",
            "basis": "estimated",
            "detectedAt": "2026-11-19T15:09:25.600Z",
            "catalogedAt": "2026-11-19T15:09:26.800Z",
        },
    }

    body = json.dumps(
        {
            "status": "success",
            "data": {
                "articles": [article],
                "pagination": {"page": 1, "limit": 2, "hasMore": False},
                "retrieval": {"completion": "complete", "retryable": False},
                "query": {"from": start, "to": end},
            },
        },
    ).encode()
    requests = []
    historical: asyncio.Queue[list[CustomData]] = asyncio.Queue()
    responses: asyncio.Queue[DataResponse] = asyncio.Queue()
    request_ids = {}

    class GridNewsActor(DataActor):
        def on_start(self) -> None:
            for filters in (params | {"keyword": " "}, params):
                request_id = self.request_data(
                    data_type,
                    client_id=client_id,
                    start=datetime.fromisoformat(start),
                    end=datetime.fromisoformat(end),
                    limit=2,
                    params=filters,
                )
                request_ids[filters["keyword"]] = request_id

        def on_data_response(self, response: DataResponse) -> None:
            responses.put_nowait(response)

        def on_historical_data(self, data: list[CustomData]) -> None:
            historical.put_nowait(data)

    async def respond(reader: asyncio.StreamReader, writer: asyncio.StreamWriter) -> None:
        try:
            requests.append(await reader.readuntil(b"\r\n\r\n"))
            writer.write(
                f"HTTP/1.1 200 OK\r\nContent-Length: {len(body)}\r\nConnection: close\r\n\r\n".encode()
                + body,
            )
            await writer.drain()
        finally:
            writer.close()
            await writer.wait_closed()

    server = await asyncio.start_server(respond, "127.0.0.1", 0)
    async with server:
        origin = f"http://127.0.0.1:{server.sockets[0].getsockname()[1]}"
        stream_url = "ws://127.0.0.1:8002"

        config = GridNewsDataClientConfig(
            api_key="gridnews-python-test-key",
            base_url_http=origin,
            base_url_ws=stream_url,
            max_requests_per_second=50,
        )

        factory = GridNewsDataClientFactory()
        node = (
            LiveNode.builder("GRIDNEWS-PYTEST", TraderId("TESTER-001"), Environment.LIVE)
            .with_load_state(False)
            .with_save_state(False)
            .with_reconciliation(False)
            .with_timeout_portfolio_secs(0)
            .with_delay_post_stop_secs(0)
            .add_data_client(str(client_id), factory, config)
            .build()
        )
        node.add_actor(GridNewsActor())
        handle = node.handle()
        task = asyncio.create_task(node.run_async())
        try:
            async with asyncio.timeout(10):
                outcomes = {}

                for _ in range(2):
                    response = await responses.get()
                    outcomes[response.correlation_id] = response

                items = await historical.get()
        finally:
            handle.stop()
            await task

    invalid = outcomes[request_ids[" "]]
    assert invalid.completed
    assert invalid.failure_reason == f"Data client {client_id} request failed"

    assert factory.name() == "GRIDNEWS"
    assert config.base_url_http == origin
    assert config.base_url_ws == stream_url
    assert config.max_requests_per_second == 50
    [request] = requests
    line, *headers = request.decode("ascii").split("\r\n")
    method, target, _ = line.split()
    url = urlsplit(target)
    assert method == "GET"
    assert url.path == "/api/query/search"
    assert "x-api-key: gridnews-python-test-key" in headers
    assert parse_qs(url.query) == {
        "q": ["assembly lines"],
        "symbols": ["OSPY,MSFT"],
        "from": [start],
        "to": [end],
        "page": ["1"],
        "limit": ["2"],
    }

    response = outcomes[request_ids["assembly lines"]]
    assert response.completed
    assert response.failure_reason is None
    assert response.client_id == client_id
    assert response.params == params
    assert response.start == 1_795_100_400_000_000_000
    assert response.end == 1_795_104_000_000_000_000
    [wrapped] = response.data
    assert items == [wrapped]
    assert historical.empty()
    assert isinstance(wrapped, CustomData)
    assert wrapped.data_type == data_type
    event = wrapped.data
    assert isinstance(event, GridNewsEvent)
    assert event.kind == "press_release"
    assert (
        GridNewsEvent.published_at.__doc__
        == "The provider's ordering time, which can be an estimate."
    )
    assert event.id == article["id"]
    assert event.title == article["title"]
    assert event.description == article["description"]
    assert event.source_url == article["sourceUrl"]
    assert isinstance(event.source, GridNewsSource)
    assert (event.source.id, event.source.name) == ("industry-wire", "Industry Wire")
    assert event.symbols == ["OSPY", "MSFT"]
    assert event.published_at_basis == "estimated"
    assert (event.published_at, event.detected_at, event.cataloged_at) == (
        published_at,
        detected_at,
        cataloged_at,
    )
    assert event.ts_event == wrapped.ts_event == detected_at
    assert event.ts_init == wrapped.ts_init == response.ts_init
    rewrapped = CustomData(data_type, event)
    assert custom_data_backend_kind(rewrapped) == "native"
    assert CustomData.from_json_bytes(bytes(rewrapped.to_json_bytes())) == wrapped


@pytest.fixture
def gridnews_article() -> dict:
    """
    Load the GridNews article fixture used for live delivery.
    """
    fixture = (
        Path(__file__).resolve().parents[5] / "crates/adapters/gridnews/test_data/article.json"
    )
    return json.loads(fixture.read_bytes())


@pytest.mark.asyncio
async def test_live_node_delivers_typed_gridnews_and_unsubscribes(gridnews_article: dict) -> None:
    """
    Route typed live news and clear the venue filter when the Python actor stops.
    """
    client_id = ClientId("GRIDNEWS")
    data_type = DataType(GridNewsEvent.__name__)
    live_items: asyncio.Queue[CustomData] = asyncio.Queue()
    commands: asyncio.Queue[dict] = asyncio.Queue()

    class GridNewsActor(DataActor):
        def on_start(self) -> None:
            self.subscribe_data(data_type, client_id, params={"symbol": "NBAY"})

        def on_data(self, data: CustomData) -> None:
            live_items.put_nowait(data)

        def on_stop(self) -> None:
            self.unsubscribe_data(data_type, client_id)

    async def receive_command(reader: asyncio.StreamReader) -> dict:
        opcode, size = await reader.readexactly(2)
        assert opcode == 0x81
        assert 0x80 < size < 0xFE
        mask = await reader.readexactly(4)
        payload = await reader.readexactly(size & 0x7F)
        return json.loads(bytes(value ^ mask[index % 4] for index, value in enumerate(payload)))

    async def send_json(writer: asyncio.StreamWriter, payload: dict) -> None:
        body = json.dumps(payload).encode()
        size = bytes([len(body)]) if len(body) < 126 else b"\x7e" + len(body).to_bytes(2, "big")
        writer.write(b"\x81" + size + body)
        await writer.drain()

    async def stream(reader: asyncio.StreamReader, writer: asyncio.StreamWriter) -> None:
        try:
            _, *lines = (await reader.readuntil(b"\r\n\r\n")).decode("ascii").splitlines()
            headers = {
                name.lower(): value
                for name, value in (line.split(": ", maxsplit=1) for line in lines if line)
            }
            assert headers["x-api-key"] == "gridnews-python-test-key"
            key = headers["sec-websocket-key"]
            digest = hashlib.sha1(
                (key + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11").encode(),
                usedforsecurity=False,
            ).digest()
            accept = base64.b64encode(digest).decode()
            writer.write(
                (
                    "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n"
                    f"Connection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
                ).encode(),
            )
            await writer.drain()
            commands.put_nowait(await receive_command(reader))
            await send_json(writer, {"type": "subscribed", "filter": {"symbols": ["NBAY"]}})
            await send_json(writer, gridnews_article)
            commands.put_nowait(await receive_command(reader))
            await send_json(writer, {"type": "unsubscribed"})
            await reader.read()
        finally:
            writer.close()
            await writer.wait_closed()

    server = await asyncio.start_server(stream, "127.0.0.1", 0)
    async with server:
        port = server.sockets[0].getsockname()[1]

        config = GridNewsDataClientConfig(
            api_key="gridnews-python-test-key",
            base_url_ws=f"ws://127.0.0.1:{port}",
        )

        node = (
            LiveNode.builder("GRIDNEWS-PYTEST", TraderId("TESTER-001"), Environment.LIVE)
            .with_load_state(False)
            .with_save_state(False)
            .with_reconciliation(False)
            .with_timeout_portfolio_secs(0)
            .with_delay_post_stop_secs(1)
            .add_data_client(str(client_id), GridNewsDataClientFactory(), config)
            .build()
        )
        node.add_actor(GridNewsActor())
        handle = node.handle()
        run = asyncio.create_task(node.run_async())
        try:
            async with asyncio.timeout(10):
                subscribe = await commands.get()
                wrapped = await live_items.get()
                handle.stop()
                unsubscribe = await commands.get()
        finally:
            handle.stop()
            await run

    assert subscribe == {"type": "subscribe", "filter": {"symbols": ["NBAY"]}}
    assert unsubscribe == {"type": "unsubscribe"}
    assert isinstance(wrapped, CustomData)
    assert wrapped.data_type == data_type
    assert custom_data_backend_kind(wrapped) == "native"
    event = wrapped.data
    assert isinstance(event, GridNewsEvent)
    assert (event.id, event.kind, event.title, event.symbols) == (
        gridnews_article["id"],
        "article",
        gridnews_article["title"],
        ["NBAY", "NBAY.A"],
    )
    assert event.ts_event == wrapped.ts_event == 1_795_096_800_123_000_000
    assert event.ts_init == wrapped.ts_init


FULL_EVENT = {
    "id": "pr-8db31",
    "kind": "press_release",
    "title": "Osprey Robotics opens a second assembly plant",
    "symbols": ["OSPY", "MSFT"],
    "ts_event": 3,
    "ts_init": 6,
    "description": "The new site adds two assembly lines.",
    "source_url": "https://wire.example/releases/osprey",
    "published_at": 4,
    "published_at_basis": "estimated",
    "detected_at": 2,
    "cataloged_at": 5,
    "withheld": True,
}

MINIMAL_EVENT = {
    "id": "news-50172",
    "kind": "article",
    "title": "Central bank updates its calendar",
    "symbols": [],
    "ts_event": 7,
    "ts_init": 8,
}

OPTIONAL_FIELDS = (
    "description",
    "source_url",
    "published_at",
    "published_at_basis",
    "detected_at",
    "cataloged_at",
)


def test_constructed_events_replay_from_catalog_in_backtest(tmp_path: Path) -> None:
    """
    Preserve constructed events in the catalog and replay them at `ts_init`.
    """
    source = GridNewsSource(id="industry-wire", name="Industry Wire")
    data_type = DataType(GridNewsEvent.__name__)

    items = [
        CustomData(data_type, GridNewsEvent(**FULL_EVENT, source=source)),
        CustomData(data_type, GridNewsEvent(**MINIMAL_EVENT)),
    ]

    catalog = ParquetDataCatalog(str(tmp_path))
    catalog.write_custom_data(items)
    loaded = catalog.query_custom_data(NautilusDataType.Custom(GridNewsEvent.__name__))
    received = []

    class GridNewsActor(DataActor):
        def on_start(self) -> None:
            self.subscribe_data(data_type)

        def on_data(self, data: CustomData) -> None:
            received.append((self.clock.timestamp_ns(), data))

    engine = BacktestEngine(BacktestEngineConfig(bypass_logging=True, run_analysis=False))
    try:
        engine.add_actor(GridNewsActor())
        engine.add_data(loaded)
        engine.run()
    finally:
        engine.dispose()

    assert received == [(6, items[0]), (8, items[1])]
    full, minimal = (item.data for _, item in received)
    assert {name: getattr(full, name) for name in FULL_EVENT} == FULL_EVENT
    assert (full.source.id, full.source.name) == ("industry-wire", "Industry Wire")
    assert minimal.withheld is False
    assert {name: getattr(minimal, name) for name in MINIMAL_EVENT} == MINIMAL_EVENT
    assert minimal.source is None
    assert [getattr(minimal, name) for name in OPTIONAL_FIELDS] == [None] * len(OPTIONAL_FIELDS)


def test_events_and_sources_compare_by_value() -> None:
    """
    Compare, hash, and display events and sources by their fields.
    """
    source = GridNewsSource(id="industry-wire", name="Industry Wire")
    event = GridNewsEvent(**FULL_EVENT, source=source)

    same = GridNewsEvent(
        **FULL_EVENT,
        source=GridNewsSource(id="industry-wire", name="Industry Wire"),
    )

    later = GridNewsEvent(**FULL_EVENT | {"ts_init": 7}, source=source)

    assert event == same
    assert event != later
    assert event.source == source
    assert source != GridNewsSource(id="industry-wire")
    assert len({event, same, later}) == 2
    assert len({source, event.source}) == 1
    assert (
        repr(source) == 'GridNewsSource { id: Some("industry-wire"), name: Some("Industry Wire") }'
    )
    assert repr(event).startswith('GridNewsEvent { id: "pr-8db31", kind: PressRelease, ')


@pytest.mark.parametrize(
    ("field", "value", "message"),
    [
        ("id", " ", "GridNews item ID is blank"),
        ("title", "", "GridNews item title is blank"),
        ("kind", "earnings_call", "Invalid GridNews item kind, was 'earnings_call'"),
    ],
)
def test_event_constructor_rejects_invalid_fields(field: str, value: str, message: str) -> None:
    """
    Apply the decoder's required text checks and reject unrecognized kinds.
    """
    with pytest.raises(ValueError, match=message):
        GridNewsEvent(**MINIMAL_EVENT | {field: value})
