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
Exercise typed FinFeed REST bindings through a real Python event loop and HTTP peer.
"""

import ast
import asyncio
import json
import os
import runpy
import subprocess
import sys
import threading
from collections import deque
from collections.abc import Iterator
from contextlib import contextmanager
from contextlib import suppress
from decimal import Decimal
from http.server import BaseHTTPRequestHandler
from http.server import ThreadingHTTPServer
from pathlib import Path
from typing import Any

import pytest
from pandas import Timestamp

from nautilus_trader.adapters import finfeed as ff
from nautilus_trader.model import BarType
from nautilus_trader.model import BookAction
from nautilus_trader.model import InstrumentId
from nautilus_trader.model import RecordFlag
from nautilus_trader.model import get_tick_scheme
from nautilus_trader.persistence import ParquetDataCatalog


TEST_DATA = Path(__file__).resolve().parents[5] / "crates/adapters/finfeed/test_data"

FIELDS = {
    "FinFeedExchange": "exchange_id market_name_institution_description website",
    "FinFeedMarket": "exchange_id market_id outcome_type outcome_name mechanism status price title description exchange source_specific_data",
    "FinFeedMarketsPage": "data next_cursor",
    "FinFeedTrade": "market_id id outcome side price quantity timestamp time_coinapi trade_id_exch_guid trade_id_exch_int_inc",
    "FinFeedQuote": "bid ask bid_volume ask_volume entry_time recv_time",
    "FinFeedActivityCurrent": "quote trade",
    "FinFeedActivityBatch": "quotes trades",
    "FinFeedBookLevel": "price size",
    "FinFeedBook": "exchange_id market_id bids asks time_exchange time_coinapi",
    "FinFeedBookEvent": "symbol_id id update_type is_sell_ask price size time_exchange time_coinapi",
    "FinFeedOhlcvPeriod": "period_id unit_name unit_count length_seconds length_months display_name",
    "FinFeedOhlcv": "market_id_exchange price_open price_high price_low price_close volume_traded trades_count time_period_start time_period_end time_open time_close",
}

ENUMS = {
    "status": "FinFeedMarketStatus",
    "outcome_type": "FinFeedOutcomeType",
    "side": "FinFeedTradeSide",
}


@contextmanager
def _peer(responses, **controls: Any) -> Iterator:
    requests = []
    pending = deque(responses)
    entered = threading.Event()
    release = threading.Event()

    class Handler(BaseHTTPRequestHandler):
        def do_GET(self) -> None:
            requests.append(
                (self.path, self.headers.get("Authorization"), self.headers.get("X-Referrer")),
            )
            status, body = pending.popleft() if pending else (500, b"")
            entered.set()

            if controls.get("block"):
                release.wait()
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            with suppress(BrokenPipeError, ConnectionResetError):
                self.wfile.write(body)

        def log_message(self, *_args: object) -> None:
            pass

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()

    base_url = f"http://127.0.0.1:{server.server_port}/v1/"

    options = {
        "api_key": controls.get("api_key", "python-rest-secret"),
        "min_request_interval_ms": 1,
        "max_concurrent_requests": 1,
        "attempt_budget": controls.get("attempt_budget", 30),
        "max_retries": 0,
    }

    if controls.get("kalshi_metadata"):
        options["kalshi_metadata_url"] = base_url

    if controls.get("client_type") is ff.FinFeedDataLoader:
        client = ff.FinFeedDataLoader(base_url=base_url, timeout_secs=10, **options)
    else:
        config = ff.FinFeedDataClientConfig(base_url_http=base_url, http_timeout_secs=10, **options)
        client = ff.FinFeedHttpClient(config)

    try:
        yield client, requests, entered, release
    finally:
        release.set()
        server.shutdown()
        server.server_close()
        thread.join(timeout=5)


def _response(name) -> bytes:
    return (TEST_DATA / name).read_bytes()


def _assert_fields(actual, expected, field=None) -> None:
    if field in ENUMS:
        assert actual == getattr(
            getattr(ff, ENUMS[field]),
            {"MultipleChoice": "MULTIPLE_CHOICE"}.get(expected, expected.upper()),
        )
    elif isinstance(expected, list):
        assert len(actual) == len(expected)
        for item, value in zip(actual, expected, strict=True):
            _assert_fields(item, value)
    elif isinstance(expected, dict) and not isinstance(actual, dict):
        for name in FIELDS[type(actual).__name__].split():
            _assert_fields(getattr(actual, name), expected.get(name), name)
    elif (
        isinstance(expected, str)
        and field is not None
        and (field.startswith("time_") or field in {"timestamp", "entry_time", "recv_time"})
    ):
        assert Timestamp(actual).value == Timestamp(expected).value
    else:
        assert actual == expected


@pytest.mark.parametrize(
    ("method", "args", "path", "fixture", "envelope"),
    [
        ("get_exchanges", (), "exchanges", "exchanges.json", None),
        ("get_exchange", ("MYRIAD",), "exchanges/MYRIAD", "exchange.json", None),
        (
            "get_listings",
            ("POLYMARKET", "listings"),
            "markets/POLYMARKET/history?limit=2",
            "polymarket-listings.json",
            None,
        ),
        (
            "get_active",
            ("POLYMARKET", "active"),
            "markets/POLYMARKET/active?limit=2&page=1",
            "active-one.json",
            None,
        ),
        (
            "get_market",
            ("MYRIAD", "Opaque/Outcome?+=%"),
            "markets/MYRIAD/Opaque%2FOutcome%3F+=%25",
            "exact-market.json",
            None,
        ),
        (
            "get_current",
            ("MYRIAD", "m"),
            "activity/MYRIAD/m/current",
            "exact-trade.json",
            "current",
        ),
        (
            "get_latest",
            ("MYRIAD", "m", "activity"),
            "activity/MYRIAD/m/latest?limit=2",
            "exact-quote.json",
            "latest",
        ),
        (
            "get_trades_history",
            ("MYRIAD", "m", "history"),
            "activity/MYRIAD/m/history/trades?date=2026-10-11&limit=2",
            "exact-trade.json",
            "array",
        ),
        (
            "get_quotes_history",
            ("MYRIAD", "m", "history"),
            "activity/MYRIAD/m/history/quotes?date=2026-10-11&limit=2",
            "exact-quote.json",
            "array",
        ),
        (
            "get_book",
            ("POLYMARKET", "m"),
            "orderbook/POLYMARKET/m/current",
            "polymarket-book.json",
            None,
        ),
        (
            "get_book_history",
            ("POLYMARKET", "m", "history"),
            "orderbook/POLYMARKET/m/history?date=2026-10-11&limit=2",
            "book-history-exact.json",
            None,
        ),
        ("get_periods", (), "ohlcv/periods", "periods.json", None),
        (
            "get_ohlcv_exchange_history",
            ("MYRIAD", "ohlcv_exchange"),
            "ohlcv/MYRIAD/history?period_id=1HRS&time_start=2026-10-11T00%3A00%3A00.0000001Z&time_end=2026-10-12T00%3A00%3A00.0000001Z&limit=2",
            "exchange-ohlcv-exact.json",
            None,
        ),
        (
            "get_ohlcv_history",
            ("POLYMARKET", "m", "ohlcv"),
            "ohlcv/POLYMARKET/m/history?period_id=1MIN&limit=2",
            "exact-bar.json",
            "array",
        ),
        (
            "get_ohlcv_latest",
            ("POLYMARKET", "m", "ohlcv"),
            "ohlcv/POLYMARKET/m/latest?period_id=1MIN&limit=2",
            "exact-bar.json",
            "array",
        ),
    ],
)
def test_read_only_operations_preserve_every_field(method, args, path, fixture, envelope) -> None:
    """
    Match every provider field, exact decimal, timestamp, route, and header.
    """
    queries = {
        "listings": ff.FinFeedListingsQuery(2),
        "active": ff.FinFeedActiveQuery(2, 1),
        "activity": ff.FinFeedActivityQuery(2),
        "history": ff.FinFeedHistoryQuery(2, date="2026-10-11"),
        "ohlcv": ff.FinFeedOhlcvQuery("1MIN", 2),
        "ohlcv_exchange": ff.FinFeedOhlcvQuery(
            "1HRS",
            2,
            time_start="2026-10-11T00:00:00.0000001Z",
            time_end="2026-10-12T00:00:00.0000001Z",
        ),
    }

    args = tuple(queries.get(arg, arg) for arg in args)
    body = _response(fixture)
    if envelope == "array":
        body = b"[" + body + b"]"
    elif envelope == "current":
        body = b'{"trade":' + body + b',"quote":' + _response("exact-quote.json") + b"}"
    elif envelope == "latest":
        body = b'{"quotes":[' + body + b'],"trades":[' + _response("exact-trade.json") + b"]}"
    expected = json.loads(body, parse_float=Decimal)
    with _peer([(200, body)]) as (client, requests, _, _):

        async def run():
            return await getattr(client, method)(*args)

        actual = asyncio.run(run())
        _assert_fields(actual, expected)
        assert requests == [(f"/v1/{path}", "python-rest-secret", "nautilus")]
        assert client.attempts_remaining == 29
        assert repr(client) == "FinFeedHttpClient"


def test_raw_trade_history_preserves_guid_and_signed_integer_ids() -> None:
    """
    Preserve full exchange identifiers through raw Python trade history.
    """
    known = _response("exact-trade.json")
    integer_field = b'"trade_id_exch_int_inc":9007199254740993'
    guid = known.replace(
        integer_field,
        b'"trade_id_exch_guid":"00000000-0000-4000-8000-000000000001"',
    )
    integer = known.replace(integer_field, b'"trade_id_exch_int_inc":-9223372036854775808')
    body = b"[" + guid + b"," + integer + b"]"

    with _peer([(200, body)]) as (client, *_):

        async def run():
            return await client.get_trades_history(
                "MYRIAD",
                "m",
                ff.FinFeedHistoryQuery(2, date="2026-10-11"),
            )

        trades = asyncio.run(run())

    assert [(trade.trade_id_exch_guid, trade.trade_id_exch_int_inc) for trade in trades] == [
        ("00000000-0000-4000-8000-000000000001", None),
        (None, -9_223_372_036_854_775_808),
    ]


def test_listing_traversal_converts_market_results() -> None:
    """
    Project collected Rust markets through the Python awaitable.
    """
    first = _response("polymarket-listings.json")
    with _peer([(200, first), (200, b'{"data":[],"next_cursor":null}')]) as (
        client,
        requests,
        _,
        _,
    ):

        async def run():
            return await client.get_listings_all(
                "POLYMARKET",
                ff.FinFeedListingsQuery(2),
                ff.FinFeedPagination(2, 2),
            )

        markets = asyncio.run(run())
        _assert_fields(markets, json.loads(first, parse_float=Decimal)["data"])
        assert [path for path, _, _ in requests] == [
            "/v1/markets/POLYMARKET/history?limit=2",
            "/v1/markets/POLYMARKET/history?limit=2&cursor=test-pair_YES",
        ]


def test_active_traversal_converts_string_results() -> None:
    """
    Project collected Rust IDs through the Python awaitable.
    """
    with _peer([(200, _response("active-one.json")), (200, b"[]")]) as (client, requests, _, _):

        async def run():
            return await client.get_active_all(
                "POLYMARKET",
                ff.FinFeedActiveQuery(2, 1),
                ff.FinFeedPagination(2, 1),
            )

        assert asyncio.run(run()) == ["opaque/ID?+=%"]
        assert [path for path, _, _ in requests] == [
            "/v1/markets/POLYMARKET/active?limit=2&page=1",
            "/v1/markets/POLYMARKET/active?limit=2&page=2",
        ]


@pytest.mark.parametrize(
    ("method", "query", "fixture", "message"),
    [
        (
            "get_listings_all",
            lambda: ff.FinFeedListingsQuery(2),
            "polymarket-listings.json",
            "listing page bound exceeded",
        ),
        (
            "get_active_all",
            lambda: ff.FinFeedActiveQuery(2, 1),
            "active-one.json",
            "active page bound exceeded",
        ),
    ],
)
def test_discovery_errors_convert_to_runtime_error(method, query, fixture, message) -> None:
    """
    Map errors from both Rust traversal methods to Python exceptions.
    """
    with _peer([(200, _response(fixture))]) as (client, requests, _, _):

        async def run():
            return await getattr(client, method)(
                "POLYMARKET",
                query(),
                ff.FinFeedPagination(1, 10),
            )

        with pytest.raises(RuntimeError, match=message):
            asyncio.run(run())
        assert len(requests) == 1


@pytest.mark.parametrize(
    ("query", "method", "message"),
    [
        (lambda: ff.FinFeedListingsQuery(0), "get_listings", "limit must be"),
        (lambda: ff.FinFeedActiveQuery(1, 0), "get_active", "page must be"),
    ],
)
def test_invalid_queries_fail_before_request(query, method, message) -> None:
    """
    Reject invalid query bounds before consuming an attempt.
    """
    with _peer([]) as (client, requests, _, _):

        async def run():
            return await getattr(client, method)("POLYMARKET", query())

        with pytest.raises(ValueError, match=message):
            asyncio.run(run())
        assert requests == []
        assert client.attempts_remaining == 30


def test_http_error_converts_to_redacted_runtime_error() -> None:
    """
    Expose the HTTP status without the credential echoed by the peer.
    """
    with _peer([(401, b"python-rest-secret")]) as (client, requests, _, _):

        async def run():
            return await client.get_exchanges()

        with pytest.raises(RuntimeError, match="FinFeed HTTP status 401") as caught:
            asyncio.run(run())
        assert "python-rest-secret" not in str(caught.value)
        assert requests == [("/v1/exchanges", "python-rest-secret", "nautilus")]


def test_malformed_response_is_redacted_and_budget_is_shared() -> None:
    """
    Keep parsing failures redacted and share the attempt budget across methods.
    """
    with _peer([(200, b"python-rest-secret")], attempt_budget=1) as (client, requests, _, _):

        async def run():
            with pytest.raises(RuntimeError, match="response parsing failed") as caught:
                await client.get_exchanges()
            assert "python-rest-secret" not in str(caught.value)
            with pytest.raises(RuntimeError, match="attempt budget exhausted"):
                await client.get_periods()

        asyncio.run(run())
        assert client.attempts_remaining == 0
        assert requests == [("/v1/exchanges", "python-rest-secret", "nautilus")]


@pytest.mark.parametrize("exchange_ohlcv", [False, True])
def test_cancellation_stops_pending_and_future_requests(exchange_ohlcv) -> None:
    """
    Permanently cancel in-flight, queued, and future calls.
    """
    with _peer([(200, _response("exchanges.json"))], block=True) as (
        client,
        requests,
        entered,
        release,
    ):

        async def run():
            operation = (
                client.get_ohlcv_exchange_history("POLYMARKET", _exchange_query())
                if exchange_ohlcv
                else client.get_exchanges()
            )
            pending = asyncio.ensure_future(operation)
            assert await asyncio.to_thread(entered.wait, 3)
            waiting = asyncio.ensure_future(client.get_periods())
            client.cancel()

            for future in (pending, waiting):
                with pytest.raises(RuntimeError, match="canceled"):
                    await asyncio.wait_for(future, 2)
            with pytest.raises(RuntimeError, match="canceled"):
                await client.get_exchanges()

        asyncio.run(run())
        release.set()
        expected_path = (
            "/v1/ohlcv/POLYMARKET/history?period_id=1HRS&time_start=2026-10-11T00%3A00%3A00.0000000Z&time_end=2026-10-12T00%3A00%3A00.0000000Z&limit=2"
            if exchange_ohlcv
            else "/v1/exchanges"
        )
        assert requests == [(expected_path, "python-rest-secret", "nautilus")]


def _exchange_query(**overrides: Any):
    values = {
        "period_id": "1HRS",
        "limit": 2,
        "time_start": "2026-10-11T00:00:00Z",
        "time_end": "2026-10-12T00:00:00Z",
    }

    values.update(overrides)
    return ff.FinFeedOhlcvQuery(**values)


@pytest.mark.parametrize(
    "overrides",
    [
        {"time_start": None},
        {"time_end": None},
        {"time_end": "2026-10-12T00:00:00.0000001Z"},
        {"limit": 0},
        {"limit": 10001},
        {"period_id": " "},
        {"time_end": "2026-10-11T00:00:00Z"},
    ],
)
def test_exchange_ohlcv_query_fails_before_admission(overrides) -> None:
    """
    Reject invalid exchange windows and caps before consuming an attempt.
    """
    with _peer([]) as (client, requests, _, _):

        async def run():
            return await client.get_ohlcv_exchange_history(
                "POLYMARKET",
                _exchange_query(**overrides),
            )

        with pytest.raises(ValueError, match=r"requires|24 hours|limit must|period_id|precede"):
            asyncio.run(run())
        assert requests == []
        assert client.attempts_remaining == 30


def test_canceling_one_python_future_releases_admission() -> None:
    """
    Release admission when Python cancels a single awaitable.
    """
    with _peer(
        [(200, _response("exchanges.json")), (200, _response("periods.json"))],
        block=True,
    ) as (
        client,
        requests,
        entered,
        release,
    ):

        async def run():
            pending = asyncio.ensure_future(client.get_exchanges())
            assert await asyncio.to_thread(entered.wait, 3)
            pending.cancel()
            with pytest.raises(asyncio.CancelledError):
                await pending
            release.set()
            periods = await asyncio.wait_for(client.get_periods(), 3)
            _assert_fields(periods, json.loads(_response("periods.json"), parse_float=Decimal))

        asyncio.run(run())
        assert [path for path, _, _ in requests] == ["/v1/exchanges", "/v1/ohlcv/periods"]


def test_raw_markets_remain_distinct_from_supported_instruments() -> None:
    """
    Retain raw metadata while checking Nautilus mappings separately.
    """
    with _peer(
        [(200, _response("exact-market.json")), (200, _response("polymarket-market.json"))],
    ) as (client, _, _, _):

        async def run():
            raw = await client.get_market("MYRIAD", "Opaque/Outcome?+=%")
            supported = await client.get_market("POLYMARKET", "m")
            return raw, supported

        raw, supported = asyncio.run(run())
        with pytest.raises(ValueError, match="outcome_type is unsupported"):
            raw.to_instrument()
        instrument = supported.to_instrument(ts_init=123456789)
        assert str(instrument.id) == f"{supported.market_id}.FINFEED_POLYMARKET"
        assert instrument.ts_init == 123456789
        assert instrument.price_precision == 4
        assert instrument.size_precision == 6
        assert raw.source_specific_data == {
            "precise": Decimal("0.9876543210987654321098765432"),
            "nested": {"token": "opaque/Token?+=%"},
        }


def test_time_queries_preserve_precision_and_reject_invalid_values() -> None:
    """
    Preserve 100 ns selectors and reject malformed time input.
    """
    start = "2026-10-11T00:00:00.0000001Z"
    end = "2026-10-11T00:00:01.0000002Z"
    history = ff.FinFeedHistoryQuery(3, time_start=start, time_end=end)
    ohlcv = ff.FinFeedOhlcvQuery("1MIN", 5, time_start=start, time_end=end)
    assert history.limit == 3
    assert history.date is None
    assert history.time_start == start
    assert history.time_end == end
    assert ohlcv.period_id == "1MIN"
    assert ohlcv.limit == 5
    assert ohlcv.time_start == start
    assert ohlcv.time_end == end
    with pytest.raises(ValueError, match="invalid time_start"):
        ff.FinFeedHistoryQuery(1, time_start="python-rest-secret")
    with pytest.raises(ValueError, match="invalid date"):
        ff.FinFeedHistoryQuery(1, date="python-rest-secret")


def test_generated_stub_matches_runtime_exports_and_result_properties() -> None:
    """
    Keep exports, typed awaitables, and every result property in generated stubs.
    """
    module_path = Path(ff.__file__)
    tree = ast.parse(module_path.with_suffix(".pyi").read_text(encoding="utf-8"))
    classes = {node.name: node for node in tree.body if isinstance(node, ast.ClassDef)}
    exports = next(
        ast.literal_eval(node.value)
        for node in tree.body
        if isinstance(node, ast.Assign)
        and any(isinstance(target, ast.Name) and target.id == "__all__" for target in node.targets)
    )
    assert exports == ff.__all__

    for name, fields in FIELDS.items():
        properties = {
            node.name
            for node in classes[name].body
            if isinstance(node, ast.FunctionDef)
            and any(
                isinstance(decorator, ast.Name) and decorator.id == "property"
                for decorator in node.decorator_list
            )
        }
        assert properties == set(fields.split())
        for field in fields.split():
            assert isinstance(vars(getattr(ff, name))[field], property) or hasattr(
                vars(getattr(ff, name))[field],
                "__get__",
            )
    methods = {
        node.name: ast.unparse(node.returns)
        for node in classes["FinFeedHttpClient"].body
        if isinstance(node, ast.FunctionDef) and node.name.startswith("get_")
    }
    assert set(methods) == {name for name in vars(ff.FinFeedHttpClient) if name.startswith("get_")}
    assert len(methods) == 18
    assert all(result.startswith("typing.Awaitable[") for result in methods.values())


def test_discovery_example_filters_raw_definitions_before_selection() -> None:
    """
    Select a checked definition after skipping an unsupported record.
    """
    example = runpy.run_path(str(TEST_DATA.parents[3] / "examples/live/finfeed/discovery.py"))
    supported = json.loads(_response("polymarket-market.json"))
    ids = json.dumps(["unsupported", supported["market_id"]]).encode()
    with _peer(
        [
            (200, ids),
            (200, _response("exact-market.json").replace(b'"Suspended"', b'"Open"')),
            (200, _response("polymarket-market.json")),
        ],
    ) as (client, requests, _, _):
        instrument = asyncio.run(example["discover"](client))
        selection = ff.FinFeedInstrumentSelection("POLYMARKET", [str(instrument.raw_symbol)])
        assert selection.exchange_id == "POLYMARKET"
        assert selection.market_ids == [supported["market_id"]]
        assert str(instrument.id) == f"{supported['market_id']}.FINFEED_POLYMARKET"
        assert [path for path, _, _ in requests] == [
            "/v1/markets/POLYMARKET/active?limit=3&page=1",
            "/v1/markets/POLYMARKET/unsupported",
            f"/v1/markets/POLYMARKET/{supported['market_id']}",
        ]


@pytest.mark.parametrize(
    ("field", "label", "enum_name"),
    [
        ("status", "Open", "FinFeedMarketStatus"),
        ("status", "Closed", "FinFeedMarketStatus"),
        ("status", "Resolved", "FinFeedMarketStatus"),
        ("status", "Suspended", "FinFeedMarketStatus"),
        ("outcome_type", "Binary", "FinFeedOutcomeType"),
        ("outcome_type", "MultipleChoice", "FinFeedOutcomeType"),
        ("outcome_type", "Numeric", "FinFeedOutcomeType"),
        ("side", "Buy", "FinFeedTradeSide"),
        ("side", "Sell", "FinFeedTradeSide"),
        ("status", "FutureStatus", "FinFeedMarketStatus"),
        ("outcome_type", "FutureOutcome", "FinFeedOutcomeType"),
        ("side", "FutureSide", "FinFeedTradeSide"),
    ],
)
def test_enum_projections_preserve_every_variant(field, label, enum_name) -> None:
    """
    Preserve all provider enum labels without inferring native semantics.
    """
    if field == "side":
        body = _response("exact-trade.json").replace(b'"side":"Buy"', f'"side":"{label}"'.encode())
        body = b'{"trade":' + body + b"}"
    else:
        original = "Suspended" if field == "status" else "MultipleChoice"
        body = _response("exact-market.json").replace(
            f'"{field}":"{original}"'.encode(),
            f'"{field}":"{label}"'.encode(),
        )
    with _peer([(200, body)]) as (client, _, _, _):

        async def run():
            if field == "side":
                return (await client.get_current("MYRIAD", "m")).trade
            return await client.get_market("MYRIAD", "m")

        actual = asyncio.run(run())
        variant = {
            "MultipleChoice": "MULTIPLE_CHOICE",
            "FutureStatus": "UNKNOWN",
            "FutureOutcome": "OTHER",
            "FutureSide": "OTHER",
        }.get(label, label.upper())
        assert getattr(actual, field) == getattr(getattr(ff, enum_name), variant)


def test_unknown_metadata_keeps_siblings_and_checked_mapping() -> None:
    """
    Retain unknown classifications while rejecting unsupported instrument semantics.
    """
    known = _response("polymarket-market.json")
    status = known.replace(b'"Open"', b'"FutureStatus"')
    outcome = known.replace(b'"Binary"', b'"FutureOutcome"')
    body = b'{"data":[' + b",".join([known, status, outcome]) + b'],"next_cursor":"next"}'
    expected = json.loads(body, parse_float=Decimal)
    expected["data"][1]["status"] = "Unknown"
    expected["data"][2]["outcome_type"] = "Other"
    with _peer([(200, body)]) as (client, _, _, _):

        async def run():
            return await client.get_listings("POLYMARKET", ff.FinFeedListingsQuery(3))

        page = asyncio.run(run())
        _assert_fields(page, expected)
        instrument = page.data[1].to_instrument(ts_init=123)
        assert str(instrument.id) == f"{page.data[0].market_id}.FINFEED_POLYMARKET"
        assert instrument.ts_init == 123
        assert instrument.expiration_ns == page.data[0].to_instrument().expiration_ns
        with pytest.raises(ValueError, match="outcome_type is unsupported") as exc:
            page.data[2].to_instrument()
        assert str(exc.value) == (
            f"Invalid FinFeed definition POLYMARKET/{page.data[2].market_id}: "
            "outcome_type is unsupported"
        )


@pytest.mark.parametrize("current", [False, True])
def test_unknown_trade_side_keeps_every_activity_field(current) -> None:
    """
    Retain exact trades and sibling quotes when a side label is unknown.
    """
    known = _response("exact-trade.json")
    unknown = known.replace(b'"Buy"', b'"FutureSide"')
    quote = _response("exact-quote.json")
    if current:
        body = b'{"trade":' + unknown + b',"quote":' + quote + b"}"
    else:
        body = b'{"trades":[' + unknown + b"," + known + b'],"quotes":[' + quote + b"]}"
    expected = json.loads(body, parse_float=Decimal)
    if current:
        expected["trade"]["side"] = "Other"
    else:
        expected["trades"][0]["side"] = "Other"
    with _peer([(200, body)]) as (client, _, _, _):

        async def run():
            if current:
                return await client.get_current("MYRIAD", "m")
            return await client.get_latest("MYRIAD", "m", ff.FinFeedActivityQuery(2))

        _assert_fields(asyncio.run(run()), expected)


@pytest.mark.parametrize(
    "kind",
    [
        "exchange",
        "market",
        "trade",
        "book",
        "period",
        "empty_current",
        "empty_batch",
        "empty_listings",
        "bar",
    ],
)
def test_nullable_results_preserve_missing_values(kind) -> None:
    """
    Keep omitted and null fields distinct from empty lists or invented values.
    """
    nullable = json.loads(_response("nullable-identifiers.json"))
    if kind in nullable:
        value = nullable[kind]
        if kind == "trade":
            value = {"trade": value}
        elif kind == "period":
            value = [value]
        body = json.dumps(value).encode()
    elif kind == "bar":
        body = _response("exact-bar.json")
        for field, value in [
            ("price_open", "0.1"),
            ("price_high", "0.9"),
            ("price_low", "0.01"),
            ("price_close", "0.5"),
        ]:
            body = body.replace(f'"{field}":{value}'.encode(), f'"{field}":null'.encode())

        for field, value in [
            ("time_open", "2026-10-11T00:00:02.0000003Z"),
            ("time_close", "2026-10-11T00:00:58.0000004Z"),
        ]:
            body = body.replace(f'"{field}":"{value}"'.encode(), f'"{field}":null'.encode())
        body = b"[" + body + b"]"
    else:
        value = {
            "empty_current": {},
            "empty_batch": {"trades": None, "quotes": []},
            "empty_listings": {"data": None, "next_cursor": None},
        }[kind]
        body = json.dumps(value).encode()
    with _peer([(200, body)]) as (client, _, _, _):
        operations = {
            "exchange": lambda: client.get_exchange("MYRIAD"),
            "market": lambda: client.get_market("MYRIAD", "m"),
            "trade": lambda: client.get_current("MYRIAD", "m"),
            "book": lambda: client.get_book("MYRIAD", "m"),
            "period": client.get_periods,
            "empty_current": lambda: client.get_current("MYRIAD", "m"),
            "empty_batch": lambda: client.get_latest("MYRIAD", "m", ff.FinFeedActivityQuery(1)),
            "empty_listings": lambda: client.get_listings("MYRIAD", ff.FinFeedListingsQuery(1)),
            "bar": lambda: client.get_ohlcv_latest("MYRIAD", "m", ff.FinFeedOhlcvQuery("1MIN", 1)),
        }

        async def run():
            return await operations[kind]()

        _assert_fields(asyncio.run(run()), json.loads(body, parse_float=Decimal))


@pytest.mark.parametrize(
    ("factory", "expected"),
    [
        (
            lambda: ff.FinFeedListingsQuery(17, "opaque/Next?+=%"),
            {"limit": 17, "cursor": "opaque/Next?+=%"},
        ),
        (lambda: ff.FinFeedActiveQuery(19, 23), {"limit": 19, "page": 23}),
        (lambda: ff.FinFeedActivityQuery(29), {"limit": 29}),
        (lambda: ff.FinFeedPagination(31, 37), {"max_pages": 31, "max_records": 37}),
        (
            lambda: ff.FinFeedHistoryQuery(41, date="2026-10-11"),
            {"limit": 41, "date": "2026-10-11", "time_start": None, "time_end": None},
        ),
    ],
)
def test_query_properties_preserve_explicit_inputs(factory, expected) -> None:
    """
    Return distinct configured query fields without swaps or defaults.
    """
    query = factory()
    assert {name: getattr(query, name) for name in expected} == expected


@pytest.mark.parametrize(
    ("factory", "message"),
    [
        (lambda: ff.FinFeedHistoryQuery(1, time_end="python-rest-secret"), "invalid time_end"),
        (
            lambda: ff.FinFeedOhlcvQuery("1MIN", 1, time_end="python-rest-secret"),
            "invalid time_end",
        ),
        (
            lambda: ff.FinFeedHttpClient(
                ff.FinFeedDataClientConfig(api_key="python-rest-secret", attempt_budget=0),
            ),
            "request controls must be positive",
        ),
        (
            lambda: ff.FinFeedHttpClient(
                ff.FinFeedDataClientConfig(
                    api_key="python-rest-secret",
                    base_url_http="http://user:python-rest-secret@localhost:8123",
                ),
            ),
            "base URL must be HTTPS",
        ),
        (
            lambda: ff.FinFeedHttpClient(
                ff.FinFeedDataClientConfig(
                    api_key="python-rest-secret",
                    proxy_url="http://user:python-rest-secret@localhost:8124/path",
                ),
            ),
            "proxy must be HTTP",
        ),
    ],
)
def test_invalid_python_controls_redact_credentials(factory, message) -> None:
    """
    Use ValueError with sanitized messages for invalid selectors and transport controls.
    """
    with pytest.raises(ValueError, match=message) as caught:
        factory()
    assert "python-rest-secret" not in str(caught.value)


@pytest.mark.parametrize("kind", ["empty", "closed", "unsupported"])
def test_discovery_example_rejects_unsupported_sample(kind) -> None:
    """
    Stop before node construction if the sample has no supported open definition.
    """
    example = runpy.run_path(str(TEST_DATA.parents[3] / "examples/live/finfeed/discovery.py"))
    responses = [(200, b"[]" if kind == "empty" else json.dumps([kind]).encode())]
    if kind == "closed":
        responses.append((200, _response("polymarket-market.json").replace(b'"Open"', b'"Closed"')))
    elif kind == "unsupported":
        responses.append((200, _response("exact-market.json").replace(b'"Suspended"', b'"Open"')))
    with _peer(responses) as (client, requests, _, _):
        with pytest.raises(RuntimeError, match="No supported open outcome in the discovery sample"):
            asyncio.run(example["discover"](client))
        assert len(requests) == len(responses)


@pytest.mark.parametrize("period", ["1SEC", "1MIN", "1HRS"])
@pytest.mark.parametrize("selector_kind", ["date", "range", "start"])
def test_flat_file_ohlcv_preserves_source_selectors_and_exact_fields(period, selector_kind) -> None:
    """
    Preserve every raw field and keep flat-file selectors separate from DB OHLCV.
    """
    start = "2026-10-11T00:00:00.0000001Z"
    end = "2026-10-11T01:00:00.0000002Z"
    selectors = {"date": "2026-10-11"} if selector_kind == "date" else {"time_start": start}
    if selector_kind == "range":
        selectors["time_end"] = end
    query = ff.FinFeedFlatFileOhlcvQuery(period, 10000, **selectors)
    body = b"[" + _response("exact-bar.json") + b"]"
    with _peer([(200, body), (200, b"[]")]) as (client, requests, _, _):

        async def run():
            flat = await client.get_ohlcv_flat_file_history("KAL/SHI", "Mixed?NO", query)
            db = await client.get_ohlcv_history(
                "KAL/SHI",
                "Mixed?NO",
                ff.FinFeedOhlcvQuery("1MIN", 1),
            )
            return flat, db

        flat, db = asyncio.run(run())
        _assert_fields(flat, json.loads(body, parse_float=Decimal))
        assert db == []
        selector = (
            "date=2026-10-11"
            if selector_kind == "date"
            else "time_start=2026-10-11T00%3A00%3A00.0000001Z"
        )

        if selector_kind == "range":
            selector += "&time_end=2026-10-11T01%3A00%3A00.0000002Z"
        assert requests == [
            (
                f"/v1/activity/KAL%2FSHI/Mixed%3FNO/history/ohlcv?period={period}&{selector}&limit=10000",
                "python-rest-secret",
                "nautilus",
            ),
            (
                "/v1/ohlcv/KAL%2FSHI/Mixed%3FNO/history?period_id=1MIN&limit=1",
                "python-rest-secret",
                "nautilus",
            ),
        ]
        assert client.attempts_remaining == 28
        assert query.period == period
        assert query.limit == 10000
        assert query.date == ("2026-10-11" if selector_kind == "date" else None)
        assert query.time_start == (None if selector_kind == "date" else start)
        assert query.time_end == (end if selector_kind == "range" else None)


@pytest.mark.parametrize(
    ("overrides", "message"),
    [
        ({"period": "1DAY"}, "flat-file period"),
        ({"period": ""}, "flat-file period"),
        ({"limit": 0}, "limit must"),
        ({"limit": 10001}, "limit must"),
        ({"date": None}, "date or time_start"),
        ({"time_start": "2026-10-11T00:00:00Z"}, "mutually exclusive"),
        ({"date": None, "time_end": "2026-10-11T01:00:00Z"}, "date or time_start"),
        (
            {
                "date": None,
                "time_start": "2026-10-11T01:00:00Z",
                "time_end": "2026-10-11T00:00:00Z",
            },
            "precede",
        ),
        ({"date": None, "time_start": "2026-10-11T00:00:00.000000001Z"}, "100 ns precision"),
    ],
)
def test_flat_file_ohlcv_validation_precedes_admission(overrides, message) -> None:
    """
    Reject invalid flat-file selectors without consuming an attempt.
    """
    values = {"period": "1MIN", "limit": 3, "date": "2026-10-11"} | overrides
    with _peer([]) as (client, requests, _, _):

        async def run():
            return await client.get_ohlcv_flat_file_history(
                "KALSHI",
                "m",
                ff.FinFeedFlatFileOhlcvQuery(**values),
            )

        with pytest.raises(ValueError, match=message):
            asyncio.run(run())
        assert requests == []
        assert client.attempts_remaining == 30


@pytest.mark.parametrize(
    ("status", "body", "message"),
    [
        (404, b"[]", "HTTP status 404"),
        (400, b"[]", "HTTP status 400"),
        (200, b"invalid", "parsing failed"),
        (200, b"overflow", "response exceeds requested record limit"),
        (200, b"[]", None),
    ],
)
def test_flat_file_ohlcv_failures_and_empty_never_fall_back(status, body, message) -> None:
    """
    Return errors and empty responses without querying another source.
    """
    if body == b"overflow":
        body = b"[" + _response("exact-bar.json") + b"," + _response("exact-bar.json") + b"]"
    with _peer([(status, body)]) as (client, requests, _, _):

        async def run():
            return await client.get_ohlcv_flat_file_history(
                "KALSHI",
                "m",
                ff.FinFeedFlatFileOhlcvQuery("1MIN", 1, date="2026-10-11"),
            )

        if message is None:
            assert asyncio.run(run()) == []
        else:
            with pytest.raises(RuntimeError, match=message):
                asyncio.run(run())
        assert requests == [
            (
                "/v1/activity/KALSHI/m/history/ohlcv?period=1MIN&date=2026-10-11&limit=1",
                "python-rest-secret",
                "nautilus",
            ),
        ]
        assert client.attempts_remaining == 29


@pytest.mark.parametrize(
    ("selectors", "message"),
    [
        ({"date": "bad"}, "invalid date"),
        ({"time_start": "bad"}, "invalid time_start"),
        ({"time_end": "bad"}, "invalid time_end"),
    ],
)
def test_flat_file_ohlcv_constructor_rejects_malformed_selectors(selectors, message) -> None:
    """
    Reject malformed dates and times at construction.
    """
    with pytest.raises(ValueError, match=message):
        ff.FinFeedFlatFileOhlcvQuery("1MIN", 1, **selectors)


@pytest.mark.parametrize("source", ["market", "flat-file", "exchange"])
@pytest.mark.parametrize("result", ["rows", "empty", "saturated", "http-error"])
def test_historical_research_example_keeps_selected_source(
    source,
    result,
    monkeypatch,
    capsys,
) -> None:
    """
    Preserve source routing, exact raw values, cancellation, and no fallback.
    """
    example = runpy.run_path(
        str(TEST_DATA.parents[3] / "examples/live/finfeed/historical_research.py"),
    )
    main = example["main"]
    status = 429 if result == "http-error" else 200
    body = b"[]" if result in ("empty", "http-error") else _response("exchange-ohlcv-exact.json")
    configs: list[ff.FinFeedDataClientConfig] = []
    with _peer([(status, body)], attempt_budget=1) as (client, requests, _, _):

        def create_client(config: ff.FinFeedDataClientConfig) -> ff.FinFeedHttpClient:
            configs.append(config)
            return client

        monkeypatch.setitem(main.__globals__, "FinFeedHttpClient", create_client)
        if result == "saturated":
            monkeypatch.setitem(main.__globals__, "LIMIT", 2)

        if result == "http-error":
            with pytest.raises(RuntimeError, match="429"):
                asyncio.run(main(source))
        else:
            asyncio.run(main(source))
        output = capsys.readouterr().out

        expected_controls = {
            "attempt_budget": 1,
            "http_timeout_secs": 20,
            "max_concurrent_requests": 1,
            "min_request_interval_ms": 10_000,
            "max_retries": 0,
        }

        assert len(configs) == 1
        assert {name: getattr(configs[0], name) for name in expected_controls} == expected_controls
        limit = 2 if result == "saturated" else 5
        market_id = example["MARKET_ID"]
        if source == "flat-file":
            endpoint = f"activity/POLYMARKET/{market_id}/history/ohlcv?period=1HRS"
        elif source == "exchange":
            endpoint = "ohlcv/POLYMARKET/history?period_id=1HRS"
        else:
            endpoint = f"ohlcv/POLYMARKET/{market_id}/history?period_id=1HRS"
        assert requests == [
            (
                f"/v1/{endpoint}&time_start=2026-10-11T00%3A00%3A00.0000000Z"
                f"&time_end=2026-10-12T00%3A00%3A00.0000000Z&limit={limit}",
                "python-rest-secret",
                "nautilus",
            ),
        ]
        assert client.attempts_remaining == 0

        if result == "http-error":
            assert output == ""
        elif result == "empty":
            assert output == (
                f"Source: {source}; rows: 0; remaining attempts: 0\n"
                "Empty sample; source coverage is unverified\n"
            )
        else:
            expected = (
                f"Source: {source}; rows: 2; remaining attempts: 0\n"
                "MixedCase/Outcome?+=%_NO 2026-10-11T00:00:00.0000001Z "
                "2026-10-11T00:01:00.0000002Z 0.5 9007199254740993.125\n"
                "unknown/YES 2026-10-12T00:00:00.0000001Z "
                "2026-10-12T01:00:00.0000002Z 0.5432109876543210987654321098 "
                "18446744073709551617.125\n"
            )

            if result == "saturated":
                expected += (
                    "Sample limit reached; more rows may exist, with no verified continuation\n"
                )
            assert output == expected

        async def check_canceled() -> None:
            with pytest.raises(RuntimeError, match="canceled"):
                await client.get_exchanges()

        asyncio.run(check_canceled())


@pytest.mark.parametrize("use_environment", [False, True])
def test_loader_reuses_metadata_and_replays_catalog(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    use_environment: bool,
) -> None:
    """
    Reuse one definition and preserve deltas through Parquet.
    """
    instrument_id = InstrumentId.from_str("TEST-OUTCOME_NO.FINFEED_POLYMARKET")
    start = Timestamp("2026-10-11T00:00:05Z")
    end = Timestamp("2026-10-11T00:00:10Z")
    batch = Timestamp("2026-10-11T00:00:05.0000001Z")

    responses = [
        (200, _response("polymarket-market.json")),
        (200, _response("book-replay.json")),
        (200, _response("book-replay.json")),
    ]

    monkeypatch.setenv("FINFEED_API_KEY", "python-rest-secret")
    with _peer(
        responses,
        client_type=ff.FinFeedDataLoader,
        api_key=None if use_environment else "python-rest-secret",
    ) as (loader, requests, *_):

        async def collect():
            instruments = await loader.request_instruments(
                [
                    ff.FinFeedInstrumentSelection("POLYMARKET", ["TEST-OUTCOME_NO"]),
                ],
            )
            instrument = instruments[0]
            first = await loader.request_book_deltas(instrument_id, start, end)
            second = await loader.request_book_deltas(instrument_id, start, end)
            return instrument, first, second

        instrument, first, second = asyncio.run(collect())

    (tmp_path / "catalog").mkdir()
    catalog = ParquetDataCatalog(str(tmp_path / "catalog"))
    catalog.write_instruments([instrument])
    catalog.write_order_book_deltas(first)

    assert loader.instrument(instrument_id) == instrument
    assert first == second
    assert first[0].instrument_id == instrument_id
    assert first[0].action == BookAction.CLEAR
    assert [delta.ts_init for delta in first] == [start.value] + [batch.value] * 3
    assert RecordFlag.F_LAST.matches(first[-1].flags)
    assert catalog.query_order_book_deltas(identifiers=[str(instrument_id)]) == first
    assert catalog.instruments(instrument_ids=[str(instrument_id)]) == [instrument]
    assert len(requests) == 3
    assert requests[0] == (
        "/v1/markets/POLYMARKET/TEST-OUTCOME_NO",
        "python-rest-secret",
        "nautilus",
    )
    assert requests[1] == requests[2]


@pytest.mark.parametrize("outcome", ["YES", "NO"])
def test_kalshi_catalog_reloads_in_fresh_process(tmp_path: Path, outcome: str) -> None:
    """
    Restore the exact Yes or complementary No grid after the metadata peer stops.
    """
    market = json.loads(_response("kalshi-market.json"))
    market["market_id"] = f"TEST-KALSHI-30_{outcome}"
    market["outcome_name"] = outcome.title()
    native_market = json.loads(_response("kalshi-native-market.json"))

    native_market["market"]["price_ranges"] = [
        {"start": "0.0000", "end": "0.2000", "step": "0.0010"},
        {"start": "0.2000", "end": "1.0000", "step": "0.0100"},
    ]

    instrument_id = InstrumentId.from_str(f"TEST-KALSHI-30_{outcome}.FINFEED_KALSHI")

    responses = [
        (200, json.dumps(market).encode()),
        (200, json.dumps(native_market).encode()),
        (200, _response("kalshi-native-event.json")),
    ]

    with _peer(responses, client_type=ff.FinFeedDataLoader, kalshi_metadata=True) as (
        loader,
        requests,
        *_,
    ):

        async def collect():
            return await loader.request_instrument(instrument_id)

        instrument = asyncio.run(collect())

    catalog = ParquetDataCatalog(str(tmp_path))
    catalog.write_instruments([instrument])
    expected = json.dumps(
        {
            "instrument": instrument.to_dict(),
            "ticks": [str(tick) for tick in get_tick_scheme(instrument.tick_scheme).ticks],
        },
        default=str,
    )
    script = """
import json
import sys
from nautilus_trader.model import get_tick_scheme
from nautilus_trader.persistence import ParquetDataCatalog

payload = json.loads(sys.stdin.read())
expected = payload["instrument"]
name = expected["tick_scheme"]
try:
    get_tick_scheme(name)
except ValueError:
    pass
else:
    raise AssertionError("tick scheme was already registered in the fresh process")

[instrument] = ParquetDataCatalog(sys.argv[1]).instruments()
assert json.loads(json.dumps(instrument.to_dict(), default=str)) == expected
scheme = get_tick_scheme(name)
assert scheme.price_precision == 6
assert [str(tick) for tick in scheme.ticks] == payload["ticks"]
assert str(instrument.next_bid_price(0.1055)) == ("0.105000" if expected["outcome"] == "Yes" else "0.100000")
assert str(instrument.next_ask_price(0.1055)) == ("0.106000" if expected["outcome"] == "Yes" else "0.110000")
print("restored")
"""
    result = subprocess.run(
        [sys.executable, "-c", script, str(tmp_path)],
        input=expected,
        capture_output=True,
        text=True,
        encoding="utf-8",
        timeout=30,
        env={
            name: os.environ[name]
            for name in ("HOME", "LANG", "LC_ALL", "LD_LIBRARY_PATH", "PATH", "SYSTEMROOT")
            if name in os.environ
        },
        check=False,
    )

    assert len(requests) == 3
    assert result.returncode == 0, result.stderr
    assert result.stdout.strip() == "restored"


def test_loader_failed_definition_refresh_preserves_metadata() -> None:
    """
    Preserve the accepted definition after a failed refresh.
    """
    instrument_id = InstrumentId.from_str("TEST-OUTCOME_NO.FINFEED_POLYMARKET")
    with _peer(
        [
            (200, _response("polymarket-market.json")),
            (404, b"{}"),
        ],
        client_type=ff.FinFeedDataLoader,
    ) as (loader, requests, *_):

        async def refresh():
            instrument = await loader.request_instrument(instrument_id)
            with pytest.raises(RuntimeError):
                await loader.request_instrument(instrument_id)
            return instrument

        instrument = asyncio.run(refresh())

    assert loader.instrument(instrument_id) == instrument
    assert len(requests) == 2


@pytest.mark.parametrize("api_key", [None, "invalid key"])
def test_loader_checks_metadata_and_limit_before_network(
    monkeypatch: pytest.MonkeyPatch,
    api_key: str | None,
) -> None:
    """
    Reject missing metadata and zero limits before HTTP admission.
    """
    monkeypatch.delenv("FINFEED_API_KEY", raising=False)
    loader = ff.FinFeedDataLoader(api_key=api_key)
    instrument_id = InstrumentId.from_str("TEST-OUTCOME_NO.FINFEED_POLYMARKET")
    start = Timestamp("2026-10-11T00:00:05Z")
    end = Timestamp("2026-10-11T00:00:10Z")

    async def request():
        with pytest.raises(RuntimeError, match="No loaded instrument"):
            await loader.request_trades(instrument_id, start, end)
        with pytest.raises(ValueError, match="number would be zero for non-zero type"):
            await loader.request_book_deltas(instrument_id, start, end, limit=0)

    asyncio.run(request())


@pytest.mark.parametrize(
    ("start", "error", "match"),
    [
        (Timestamp("2026-10-11T00:00:05"), TypeError, "non-None tzinfo"),
        (Timestamp("1969-12-31T23:59:59Z"), ValueError, "cannot be negative"),
    ],
)
def test_loader_rejects_naive_and_pre_epoch_bounds(
    start: Timestamp,
    error: type[Exception],
    match: str,
) -> None:
    """
    Reject bounds without a time zone or before the UNIX epoch before any request.
    """
    loader = ff.FinFeedDataLoader(api_key="python-rest-secret")
    instrument_id = InstrumentId.from_str("TEST-OUTCOME_NO.FINFEED_POLYMARKET")
    end = Timestamp("2026-10-11T00:00:10Z")

    async def request():
        await loader.request_book_deltas(instrument_id, start, end)

    with pytest.raises(error, match=match):
        asyncio.run(request())


@pytest.mark.parametrize(
    ("method", "subject", "bodies", "start", "end", "expected"),
    [
        pytest.param(
            "request_quotes",
            InstrumentId.from_str("TEST-OUTCOME_NO.FINFEED_POLYMARKET"),
            ["client-quotes.json"],
            Timestamp("2026-10-11T00:00:01Z"),
            Timestamp("2026-10-11T00:00:02Z"),
            ["2026-10-11T00:00:01Z", "2026-10-11T00:00:02Z", "2026-10-11T00:00:02Z"],
            id="quotes",
        ),
        pytest.param(
            "request_trades",
            InstrumentId.from_str("TEST-OUTCOME_NO.FINFEED_POLYMARKET"),
            ["client-trades.json"],
            Timestamp("2026-10-11T00:00:01Z"),
            Timestamp("2026-10-11T00:00:02Z"),
            ["2026-10-11T00:00:01Z", "2026-10-11T00:00:02Z", "2026-10-11T00:00:02Z"],
            id="trades",
        ),
        pytest.param(
            "request_bars",
            BarType.from_str("TEST-OUTCOME_NO.FINFEED_POLYMARKET-1-MINUTE-LAST-EXTERNAL"),
            ["periods.json", "client-bars.json"],
            Timestamp("2020-10-11T00:00:00Z"),
            Timestamp("2020-10-11T00:02:00Z"),
            ["2020-10-11T00:01:00Z", "2020-10-11T00:02:00Z"],
            id="bars",
        ),
    ],
)
def test_loader_history_keeps_records_within_datetime_bounds(
    method: str,
    subject: InstrumentId | BarType,
    bodies: list[str],
    start: Timestamp,
    end: Timestamp,
    expected: list[str],
) -> None:
    """
    Apply both inclusive datetime bounds to quote, trade, and bar history.
    """
    instrument_id = InstrumentId.from_str("TEST-OUTCOME_NO.FINFEED_POLYMARKET")
    responses = [(200, _response("polymarket-market.json"))]
    responses += [(200, _response(body)) for body in bodies]

    with _peer(responses, client_type=ff.FinFeedDataLoader) as (loader, *_):

        async def collect():
            await loader.request_instrument(instrument_id)
            return await getattr(loader, method)(subject, start, end)

        records = asyncio.run(collect())

    assert [record.ts_init for record in records] == [Timestamp(ts).value for ts in expected]
