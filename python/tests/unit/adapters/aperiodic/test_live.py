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
Exercise the live Python node against local Aperiodic and Binance peers.
"""

import asyncio
import base64
import hashlib
import json
import time
from datetime import UTC
from datetime import datetime
from decimal import Decimal
from pathlib import Path
from urllib.parse import urlsplit

import pyarrow as pa
import pyarrow.parquet as pq
import pytest
import simplejson

from nautilus_trader.adapters.aperiodic import AperiodicAggregate
from nautilus_trader.adapters.aperiodic import AperiodicChannel
from nautilus_trader.adapters.aperiodic import AperiodicDataClientConfig
from nautilus_trader.adapters.aperiodic import AperiodicDataClientFactory
from nautilus_trader.adapters.aperiodic import AperiodicDataset
from nautilus_trader.adapters.aperiodic import AperiodicFlow
from nautilus_trader.adapters.aperiodic import AperiodicOhlcv
from nautilus_trader.adapters.aperiodic import AperiodicRowSource
from nautilus_trader.adapters.aperiodic import AperiodicSeries
from nautilus_trader.adapters.binance import BinanceDataClientConfig
from nautilus_trader.adapters.binance import BinanceDataClientFactory
from nautilus_trader.adapters.binance import BinanceProductType
from nautilus_trader.common import DataActor
from nautilus_trader.common import DataResponse
from nautilus_trader.common import Environment
from nautilus_trader.config import ImportableControllerConfig
from nautilus_trader.live import LiveNode
from nautilus_trader.model import Bar
from nautilus_trader.model import BarType
from nautilus_trader.model import ClientId
from nautilus_trader.model import CustomData
from nautilus_trader.model import InstrumentId
from nautilus_trader.model import TraderId
from nautilus_trader.trading import Controller


ADAPTERS = Path(__file__).resolve().parents[5] / "crates" / "adapters"
APERIODIC = ClientId("APERIODIC")
BINANCE = ClientId("BINANCE")
INSTRUMENT = InstrumentId.from_str("BTCUSDT-PERP.BINANCE")
BAR_TYPE = BarType.from_str(f"{INSTRUMENT}-1-MINUTE-LAST-EXTERNAL")
DATASETS = (AperiodicDataset.OHLCV, AperiodicDataset.FLOW)
PAYLOAD_TYPES = (AperiodicOhlcv, AperiodicFlow)
DATASET_NAMES = ("ohlcv", "flow")
MINUTE_US = 60_000_000


class RetirementController(Controller):
    """
    Control actor retirement through the live node controller.
    """

    current = None

    def on_start(self) -> None:
        """
        Capture the registered controller for lifecycle assertions.
        """
        type(self).current = self


@pytest.mark.asyncio
@pytest.mark.parametrize(
    ("dataset", "dataset_name", "payload_type", "frame_index"),
    [
        (AperiodicDataset.OHLCV, "ohlcv", AperiodicOhlcv, 4),
        (AperiodicDataset.FLOW, "flow", AperiodicFlow, 8),
    ],
)
async def test_all_symbol_rows_reach_existing_exact_python_topics(
    monkeypatch: pytest.MonkeyPatch,
    dataset: AperiodicDataset,
    dataset_name: str,
    payload_type: type,
    frame_index: int,
) -> None:
    """
    Deliver wide replay through the existing BTCUSDT and provider-series topics.
    """
    monkeypatch.setenv("NO_PROXY", "127.0.0.1")
    monkeypatch.setenv("no_proxy", "127.0.0.1")
    exchange = "binance-futures"
    channel = AperiodicChannel(dataset, exchange, "1m")
    btc_type = dataset.data_type(INSTRUMENT)
    eth_symbol = "perpetual-ETH-USDT:USDT"
    eth_type = AperiodicSeries(dataset, exchange, eth_symbol, "1m", "true").data_type()
    rows = asyncio.Queue()
    fixture = ADAPTERS / "aperiodic" / "test_data" / "stream.json"
    frame = json.loads(fixture.read_bytes(), parse_float=Decimal)[frame_index]
    open_us = frame["data"]["time"]
    since = open_us // 1_000

    class Capture(DataActor):
        def on_start(self) -> None:
            self.subscribe_data(btc_type)
            self.subscribe_data(eth_type)
            self.subscribe_data(channel.data_type(), APERIODIC, params={"since": since})

        def on_data(self, data: CustomData) -> None:
            rows.put_nowait(data)

    async def serve(reader: asyncio.StreamReader, writer: asyncio.StreamWriter) -> None:
        try:
            request = (await reader.readuntil(b"\r\n\r\n")).decode("ascii")
            await _upgrade(request, writer)
            opcode, payload = await _read_frame(reader)
            assert opcode == 1
            command = json.loads(payload)
            assert command == {
                "op": "subscribe",
                "id": command["id"],
                "channels": [
                    {
                        "dataset": dataset_name,
                        "exchange": exchange,
                        "interval": "1m",
                        "since": since,
                    },
                ],
            }
            channel_name = frame["channel"]
            await _send_json(
                writer,
                {"op": "subscribed", "id": command["id"], "channels": [channel_name]},
            )
            await _send_json(
                writer,
                {
                    "channel": channel_name,
                    "replay": True,
                    "time": since,
                    "data": [frame["data"], {**frame["data"], "symbol": eth_symbol}],
                },
            )
            await _send_json(
                writer,
                {
                    "op": "replayed",
                    "id": command["id"],
                    "channel": channel_name,
                    "from": since,
                    "to": since,
                    "bars": 1,
                    "rows": 2,
                },
            )
            opcode, payload = await _read_frame(reader)
            if opcode == 8:
                await _send_frame(writer, 8, payload)
        except asyncio.IncompleteReadError:
            pass
        finally:
            writer.close()
            await writer.wait_closed()

    server = await asyncio.start_server(serve, "127.0.0.1", 0)
    async with server:
        port = server.sockets[0].getsockname()[1]

        config = AperiodicDataClientConfig(
            api_key="python-test-key",
            base_url_ws=f"ws://127.0.0.1:{port}/aperiodic",
            publish_instrument=False,
        )

        node = (
            LiveNode.builder("APERIODIC-ALL-SYMBOLS", TraderId("TESTER-003"), Environment.LIVE)
            .with_reconciliation(False)
            .with_timeout_portfolio_secs(0)
            .with_delay_post_stop_secs(0)
            .add_data_client("APERIODIC", AperiodicDataClientFactory(), config)
            .build()
        )
        node.add_actor(Capture())
        handle = node.handle()
        run = asyncio.create_task(node.run_async())
        try:
            async with asyncio.timeout(5):
                btc = await rows.get()
                eth = await rows.get()
        finally:
            handle.stop()
            await run

    assert (btc.data_type, eth.data_type) == (btc_type, eth_type)
    assert (type(btc.data), type(eth.data)) == (payload_type, AperiodicAggregate)
    assert btc.ts_event == eth.ts_event == (open_us + MINUTE_US) * 1_000
    assert btc.data.source == eth.data.source == AperiodicRowSource.REPLAY


@pytest.mark.asyncio
async def test_provider_only_live_series_routes_to_python_actor(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """
    Deliver replay and live rows for a provider-only market to its exact custom topic.
    """
    monkeypatch.setenv("NO_PROXY", "127.0.0.1")
    monkeypatch.setenv("no_proxy", "127.0.0.1")
    symbol = "perpetual-BTC-USD:BTC"
    channel = "vtwap.okx-perps.1m"
    series = AperiodicSeries(AperiodicDataset.VTWAP, "okx-perps", symbol, "1m", "true")
    data_type = series.data_type()
    rows = asyncio.Queue()
    open_us = 1_785_542_400_000_000
    since = open_us // 1_000

    class Capture(DataActor):
        def on_start(self) -> None:
            self.subscribe_data(data_type, APERIODIC, params={"since": since})

        def on_data(self, data: CustomData) -> None:
            rows.put_nowait(data)

    async def serve(reader: asyncio.StreamReader, writer: asyncio.StreamWriter) -> None:
        try:
            request = (await reader.readuntil(b"\r\n\r\n")).decode("ascii")
            await _upgrade(request, writer)
            opcode, payload = await _read_frame(reader)
            assert opcode == 1
            command = json.loads(payload)
            assert command == {
                "op": "subscribe",
                "id": command["id"],
                "channels": [
                    {
                        "dataset": "vtwap",
                        "exchange": "okx-perps",
                        "interval": "1m",
                        "symbols": [symbol],
                        "since": since,
                    },
                ],
            }
            await _send_json(
                writer,
                {"op": "subscribed", "id": command["id"], "channels": [channel]},
            )

            row = {
                "exchange": 21,
                "symbol": symbol,
                "interval": "1m",
                "timestamp_type": "true",
                "time": open_us,
                "day": "2026-08-01",
                "vwap": Decimal("105.125000000000000001"),
                "twap": None,
            }

            await _send_json(
                writer,
                {"channel": channel, "data": {**row, "time": open_us + MINUTE_US}},
            )
            await _send_json(
                writer,
                {"channel": channel, "replay": True, "time": since, "data": [row]},
            )
            await _send_json(
                writer,
                {
                    "op": "replayed",
                    "id": command["id"],
                    "channel": channel,
                    "from": since,
                    "to": since,
                    "bars": 1,
                    "rows": 1,
                    "missing": [],
                    "truncated": False,
                },
            )

            while True:
                opcode, payload = await _read_frame(reader)
                if opcode == 8:
                    await _send_frame(writer, 8, payload)
                    break
        except asyncio.IncompleteReadError:
            pass
        finally:
            writer.close()
            await writer.wait_closed()

    server = await asyncio.start_server(serve, "127.0.0.1", 0)
    async with server:
        port = server.sockets[0].getsockname()[1]

        config = AperiodicDataClientConfig(
            api_key="python-test-key",
            base_url_ws=f"ws://127.0.0.1:{port}/aperiodic",
            publish_instrument=False,
        )

        node = (
            LiveNode.builder("APERIODIC-PROVIDER-SERIES", TraderId("TESTER-002"), Environment.LIVE)
            .with_reconciliation(False)
            .with_timeout_portfolio_secs(0)
            .with_delay_post_stop_secs(0)
            .add_data_client("APERIODIC", AperiodicDataClientFactory(), config)
            .build()
        )
        node.add_actor(Capture())
        handle = node.handle()
        run = asyncio.create_task(node.run_async())
        try:
            row = await asyncio.wait_for(rows.get(), timeout=5)
            live = await asyncio.wait_for(rows.get(), timeout=5)
        finally:
            handle.stop()
            await run

    assert row.data_type == data_type
    assert row.data_type.identifier is None
    assert type(row.data) is AperiodicAggregate
    assert row.data.instrument_id is None
    assert row.data.ts_open == open_us * 1_000
    assert row.ts_event == (open_us + MINUTE_US) * 1_000
    assert row.data.source == AperiodicRowSource.REPLAY
    assert row.data.fields == {"vwap": Decimal("105.125000000000000001"), "twap": None}
    assert live.data_type == data_type
    assert live.data.source == AperiodicRowSource.LIVE
    assert live.data.ts_open == (open_us + MINUTE_US) * 1_000
    assert live.ts_event == (open_us + 2 * MINUTE_US) * 1_000
    assert live.data.fields == row.data.fields


@pytest.mark.asyncio
async def test_custom_topics_history_and_binance_instrument_ownership(  # noqa: C901 - One node must exercise both paths through retirement
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """
    Keep both custom topics and the native bar route active in the same node.
    """
    monkeypatch.setenv("NO_PROXY", "127.0.0.1")
    monkeypatch.setenv("no_proxy", "127.0.0.1")
    fixture = ADAPTERS / "aperiodic" / "test_data"
    raw_frames = json.loads((fixture / "stream.json").read_bytes(), parse_float=Decimal)
    frames = [raw_frames[index] for index in (4, 8)]
    frames[0]["data"]["open"] = Decimal("101.10000000000000000001")
    frames[1]["data"]["flow_toxicity_score"] = None
    channels = [frame["channel"] for frame in frames]
    schemas = json.loads((fixture / "parquet_schema.json").read_bytes())
    objects = {
        name: _history_file(frame["data"], schemas[name])
        for name, frame in zip(DATASET_NAMES, frames, strict=True)
    }
    binance = ADAPTERS / "binance" / "test_data" / "futures"
    exchange_info = json.loads((binance / "http_json" / "exchange_info_usdm.json").read_bytes())
    exchange_info["symbols"] = [
        symbol for symbol in exchange_info["symbols"] if symbol["symbol"] == "BTCUSDT"
    ]
    native = json.loads((binance / "market_data_json" / "kline_stream_closed.json").read_bytes())
    open_us = frames[0]["data"]["time"]
    close_ns = (open_us + MINUTE_US) * 1_000
    native["E"] = close_ns // 1_000_000
    native["k"].update(
        t=open_us // 1_000,
        T=native["E"] - 1,
        o="201.1",
        h="203.4",
        l="199.6",
        c="202.3",
    )
    types = [dataset.data_type(INSTRUMENT) for dataset in DATASETS]

    commands = asyncio.Queue()
    rows = asyncio.Queue()
    barriers = asyncio.Queue()
    history = asyncio.Queue()
    bars = asyncio.Queue()
    retired_rows = []
    metadata_requests = []
    requests = {}
    peer_errors = []
    websocket_tasks = set()

    class FlowActor(DataActor):
        def on_start(self) -> None:
            self.subscribe_data(types[1], APERIODIC)

        def on_data(self, data: CustomData) -> None:
            retired_rows.append(data)

    class OhlcvBarrierActor(DataActor):
        def on_start(self) -> None:
            self.subscribe_data(types[0], APERIODIC)

        def on_data(self, data: CustomData) -> None:
            barriers.put_nowait(data)

    class CoexistenceActor(DataActor):
        def on_start(self) -> None:
            self.subscribe_bars(BAR_TYPE, BINANCE)
            close = datetime.fromtimestamp(close_ns // 1_000_000_000, tz=UTC)

            for name, data_type in zip(DATASET_NAMES, types, strict=True):
                self.subscribe_data(data_type, APERIODIC)
                requests[name] = self.request_data(
                    data_type,
                    APERIODIC,
                    start=close,
                    end=close,
                    params={"dataset": name},
                )

        def on_stop(self) -> None:
            for data_type in types:
                self.unsubscribe_data(data_type, APERIODIC)

        def on_data(self, data: CustomData) -> None:
            rows.put_nowait(data)

        def on_bar(self, bar: Bar) -> None:
            bars.put_nowait(bar)

        def on_data_response(self, response: DataResponse) -> None:
            history.put_nowait(response)

    async def serve(reader: asyncio.StreamReader, writer: asyncio.StreamWriter) -> None:
        task = asyncio.current_task()
        websocket_tasks.add(task)
        try:
            request = (await reader.readuntil(b"\r\n\r\n")).decode("ascii")
            path = urlsplit(request.split()[1]).path
            if path == "/fapi/v1/exchangeInfo":
                metadata_requests.append(request)
                await _send_http(writer, json.dumps(exchange_info).encode())
            elif path.startswith("/api/v1/data/"):
                name = path.rsplit("/", 1)[1]
                assert "timestamp=true" in request
                assert "interval=1m" in request

                body = {
                    "files": [
                        {"year": 2026, "month": 8, "day": 2, "url": f"{origin}/objects/{name}"},
                    ],
                    "expires_at": "2099-01-01T00:00:00Z",
                }

                await _send_http(writer, json.dumps(body).encode())
            elif path.startswith("/objects/"):
                await _send_http(writer, objects[path.rsplit("/", 1)[1]])
            elif path in {"/aperiodic", "/binance"}:
                await _serve_socket(path, request, reader, writer, channels, commands)
            else:
                peer_errors.append(AssertionError(f"Unexpected mock route {path}"))
        except (asyncio.IncompleteReadError, ConnectionResetError):
            pass
        except Exception as e:
            peer_errors.append(e)
        finally:
            writer.close()
            await writer.wait_closed()
            websocket_tasks.discard(task)

    server = await asyncio.start_server(serve, "127.0.0.1", 0)
    async with server:
        port = server.sockets[0].getsockname()[1]
        origin = f"http://127.0.0.1:{port}"
        node = (
            LiveNode.builder("APERIODIC-CONFORMANCE", TraderId("TESTER-001"), Environment.LIVE)
            .with_reconciliation(reconciliation=False)
            .with_timeout_connection_secs(5)
            .with_timeout_portfolio_secs(0)
            .with_delay_post_stop_secs(0)
            .with_controller(
                ImportableControllerConfig(
                    controller_path=f"{__name__}:RetirementController",
                    config_path="nautilus_trader.config:DataActorConfig",
                    config={},
                ),
            )
            .add_data_client(
                "BINANCE",
                BinanceDataClientFactory(),
                BinanceDataClientConfig(
                    product_type=BinanceProductType.USD_M,
                    base_url_http=origin,
                    base_url_ws=f"ws://127.0.0.1:{port}/binance",
                ),
            )
            .add_data_client(
                "APERIODIC",
                AperiodicDataClientFactory(),
                AperiodicDataClientConfig(
                    api_key="python-test-key",
                    base_url_http=f"{origin}/api/v1",
                    base_url_ws=f"ws://127.0.0.1:{port}/aperiodic",
                    base_url_http_binance=origin,
                    publish_instrument=False,
                ),
            )
            .build()
        )
        actor = CoexistenceActor()
        retiring = FlowActor()
        barrier_actor = OhlcvBarrierActor()
        node.add_actor(actor)
        node.add_actor(retiring)
        node.add_actor(barrier_actor)
        cache = node.cache
        handle = node.handle()
        run = asyncio.create_task(node.run_async())
        try:
            async with asyncio.timeout(8):
                aperiodic, binance_ws = await _await_subscriptions(commands)
                assert len(metadata_requests) == 1
                definition = cache.instrument(INSTRUMENT)
                assert definition.id == INSTRUMENT
                assert definition.price_increment.as_decimal() == Decimal("0.1")

                replies = await _assert_history(history, requests, close_ns)
                assert not actor.has_pending_requests()

                before = time.time_ns()
                await _send_frame(aperiodic, 1, b'{"broken')
                for frame in frames:
                    await _send_json(aperiodic, frame)
                await _send_json(binance_ws, native)
                live = [await rows.get(), await rows.get()]
                initial_barrier = await barriers.get()
                bar = await bars.get()
                after = time.time_ns()

                for i, (name, frame) in enumerate(zip(DATASET_NAMES, frames, strict=True)):
                    row = live[i]
                    _assert_payload(
                        row,
                        types[i],
                        PAYLOAD_TYPES[i],
                        frame["data"],
                        schemas[name],
                        close_ns,
                    )
                    assert before <= row.ts_init <= after
                    historical = replies[name]
                    _assert_payload(
                        historical,
                        types[i],
                        PAYLOAD_TYPES[i],
                        frame["data"],
                        schemas[name],
                        close_ns,
                        parquet=True,
                    )
                    assert historical.ts_init == close_ns
                assert retired_rows == [live[1]]
                assert live[0].data_type.topic != live[1].data_type.topic
                assert live[0].data.open == Decimal("101.10000000000000000001")
                assert (initial_barrier.data_type, initial_barrier.ts_event) == (
                    types[0],
                    close_ns,
                )
                assert bar.bar_type == BAR_TYPE
                assert bar.close.as_decimal() == Decimal("202.3")

                controller = RetirementController.current
                assert controller is not None
                controller.remove_actor(retiring.actor_id)
                assert retiring.is_disposed()
                late = frames[1]
                late["data"]["time"] += MINUTE_US
                await _send_json(aperiodic, late)
                survivor = await rows.get()
                assert (survivor.data_type, survivor.ts_event) == (
                    types[1],
                    close_ns + MINUTE_US * 1_000,
                )
                assert retired_rows == [live[1]]

                controller.stop_actor(actor.actor_id)
                await _await_unsubscriptions(commands)

                for frame in reversed(frames):
                    frame["data"]["time"] += 2 * MINUTE_US
                    await _send_json(aperiodic, frame)
                barrier = await barriers.get()
                assert (barrier.data_type, barrier.ts_event) == (
                    types[0],
                    close_ns + 2 * MINUTE_US * 1_000,
                )
                await _send_frame(aperiodic, 9, b"retired")
                assert await commands.get() == ("/aperiodic", 10, b"retired")
                assert rows.empty()
        finally:
            handle.stop()
            await asyncio.wait_for(run, timeout=8)
            node.dispose()
            RetirementController.current = None

            if websocket_tasks:
                await asyncio.wait_for(asyncio.gather(*websocket_tasks), timeout=5)
    assert not peer_errors


async def _await_subscriptions(commands: asyncio.Queue):
    subscriptions = {}
    aperiodic = None
    binance = None
    while set(subscriptions) != set(DATASET_NAMES) or binance is None:
        path, command, writer = await commands.get()
        if path == "/aperiodic":
            assert command["op"] == "subscribe"
            aperiodic = writer

            for item in command["channels"]:
                name = item["dataset"]
                assert name in DATASET_NAMES
                assert name not in subscriptions
                subscriptions[name] = item
        else:
            assert command["method"] == "SUBSCRIBE"
            assert command["params"] == ["btcusdt@kline_1m"]
            binance = writer
    assert subscriptions == {
        name: {
            "dataset": name,
            "exchange": "binance-futures",
            "interval": "1m",
            "symbols": ["perpetual-BTC-USDT:USDT"],
        }
        for name in DATASET_NAMES
    }
    return aperiodic, binance


async def _await_unsubscriptions(commands: asyncio.Queue) -> None:
    remaining = {"flow"}
    while remaining:
        path, command, _ = await commands.get()
        assert path == "/aperiodic"
        assert command["op"] == "unsubscribe"
        for item in command["channels"]:
            remaining.remove(item["dataset"])


async def _assert_history(
    history: asyncio.Queue,
    requests: dict[str, str],
    close_ns: int,
) -> dict[str, CustomData]:
    replies = {}

    for _ in DATASET_NAMES:
        response = await history.get()
        name = response.params["dataset"]
        assert response.completed
        assert response.failure_reason is None
        assert response.correlation_id == requests[name]
        assert response.client_id == APERIODIC
        assert (response.start, response.end) == (close_ns, close_ns)
        [row] = response.data
        replies[name] = row
    assert set(replies) == set(DATASET_NAMES)
    return replies


async def _serve_socket(
    path: str,
    request: str,
    reader: asyncio.StreamReader,
    writer: asyncio.StreamWriter,
    channels: list[str],
    commands: asyncio.Queue,
) -> None:
    await _upgrade(request, writer)

    while True:
        opcode, payload = await _read_frame(reader)
        if opcode == 8:
            await _send_frame(writer, 8, payload)
            return

        if opcode == 9:
            await _send_frame(writer, 10, payload)
            continue

        if opcode == 10:
            commands.put_nowait((path, opcode, payload))
            continue
        assert opcode == 1
        command = json.loads(payload)
        if path == "/binance":
            response = {"id": command["id"], "result": None}
        else:
            selected = [
                channels[DATASET_NAMES.index(item["dataset"])] for item in command["channels"]
            ]

            response = {
                "op": {"subscribe": "subscribed", "unsubscribe": "unsubscribed"}[command["op"]],
                "id": command["id"],
                "channels": selected,
            }
        await _send_json(writer, response)
        commands.put_nowait((path, command, writer))


def _assert_payload(
    row,
    data_type,
    payload_type,
    fields,
    schema,
    close_ns,
    *,
    parquet=False,
) -> None:
    assert row.data_type == data_type
    assert row.data_type.type_name == payload_type.__name__
    assert row.data_type.identifier == str(INSTRUMENT)
    assert row.data_type.metadata == {"interval": "1m", "timestamp_type": "true"}
    payload = row.data
    assert type(payload) is payload_type
    assert payload.instrument_id == INSTRUMENT
    assert (row.ts_event, payload.ts_event, payload.ts_init) == (close_ns, close_ns, row.ts_init)

    for field, kind in schema.items():
        if field == "time":
            continue
        expected = fields[field]
        if parquet and expected is not None and kind == "float32":
            expected = pa.scalar(float(expected), type=pa.float32()).as_py()

        if expected is not None and (payload_type is AperiodicOhlcv or "volume" in field):
            expected = Decimal(expected)
            if parquet and kind == "float64":
                expected = Decimal(str(float(expected)))
        elif isinstance(expected, Decimal):
            expected = float(expected)
        assert getattr(payload, field) == expected, field


def _history_file(fields: dict, schema: dict) -> bytes:
    kinds = {
        "timestamp[us]": pa.timestamp("us"),
        "float32": pa.float32(),
        "float64": pa.float64(),
        "int32": pa.int32(),
    }

    columns = {
        key: pa.array(
            [float(fields[key]) if isinstance(fields[key], Decimal) else fields[key]],
            type=kinds[kind],
        )
        for key, kind in schema.items()
    }
    with pa.BufferOutputStream() as sink:
        pq.write_table(pa.table(columns), sink, compression="zstd")
        return sink.getvalue().to_pybytes()


async def _send_http(writer: asyncio.StreamWriter, body: bytes) -> None:
    writer.write(
        f"HTTP/1.1 200 OK\r\nContent-Length: {len(body)}\r\nConnection: close\r\n\r\n".encode()
        + body,
    )
    await writer.drain()


async def _upgrade(request: str, writer: asyncio.StreamWriter) -> None:
    key = next(
        line.split(":", 1)[1].strip()
        for line in request.splitlines()
        if line.lower().startswith("sec-websocket-key:")
    )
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


async def _read_frame(reader: asyncio.StreamReader) -> tuple[int, bytes]:
    opcode, length = await reader.readexactly(2)
    assert opcode & 0x80
    assert length & 0x80
    length &= 0x7F
    if length == 126:
        length = int.from_bytes(await reader.readexactly(2), "big")
    assert length < 65_536
    mask = await reader.readexactly(4)
    data = await reader.readexactly(length)
    return opcode & 0x0F, bytes(value ^ mask[i % 4] for i, value in enumerate(data))


async def _send_json(writer: asyncio.StreamWriter, data: dict) -> None:
    payload = simplejson.dumps(data, use_decimal=True).encode()
    await _send_frame(writer, 1, payload)


async def _send_frame(writer: asyncio.StreamWriter, opcode: int, payload: bytes) -> None:
    first = bytes([0x80 | opcode])
    size = len(payload)
    prefix = bytes([size]) if size < 126 else bytes([126]) + size.to_bytes(2, "big")
    writer.write(first + prefix + payload)
    await writer.drain()
