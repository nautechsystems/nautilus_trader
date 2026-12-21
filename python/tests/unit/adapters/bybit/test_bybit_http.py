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
Tests Bybit order requests through the Python HTTP client.
"""

import json
from collections.abc import Iterator
from http.server import BaseHTTPRequestHandler
from http.server import ThreadingHTTPServer
from pathlib import Path
from threading import Thread

import pytest

from nautilus_trader.adapters.bybit import BybitHttpClient
from nautilus_trader.adapters.bybit import BybitProductType
from nautilus_trader.model import AccountId
from nautilus_trader.model import ClientOrderId
from nautilus_trader.model import InstrumentId
from nautilus_trader.model import OrderSide
from nautilus_trader.model import OrderType
from nautilus_trader.model import Price
from nautilus_trader.model import Quantity
from nautilus_trader.model import TimeInForce
from nautilus_trader.model import VenueOrderId


@pytest.fixture
def order_requests(
    request: pytest.FixtureRequest,
) -> Iterator[tuple[BybitHttpClient, list[dict[str, object]]]]:
    """
    Capture orders sent through the Python HTTP client.
    """
    requests = []
    fixture = getattr(request, "param", "http_get_instruments_linear.json")
    instruments = (
        Path(__file__).resolve().parents[5] / "crates/adapters/bybit/test_data" / fixture
    ).read_bytes()

    class OrderRequestHandler(BaseHTTPRequestHandler):
        def do_GET(self) -> None:
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(instruments)))
            self.end_headers()
            self.wfile.write(instruments)

        def do_POST(self) -> None:
            requests.append(json.loads(self.rfile.read(int(self.headers["Content-Length"]))))
            body = json.dumps(
                {
                    "retCode": 10001,
                    "retMsg": "captured order",
                    "result": {},
                    "time": 1704470400123,
                },
            ).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, _format: str, *_args: object) -> None:
            pass

    server = ThreadingHTTPServer(("127.0.0.1", 0), OrderRequestHandler)
    thread = Thread(target=server.serve_forever, daemon=True)
    thread.start()

    client = BybitHttpClient(
        api_key="test_key",
        api_secret="test_secret",
        base_url=f"http://127.0.0.1:{server.server_port}",
        max_retries=0,
    )

    try:
        yield client, requests
    finally:
        server.shutdown()
        server.server_close()
        thread.join()


@pytest.mark.parametrize(
    ("quantity", "price", "trigger_price"),
    [
        pytest.param(None, None, "1732.45", id="trigger-only"),
        pytest.param("0.023", "1741.23", "1732.45", id="combined"),
        pytest.param("0.023", "1741.23", None, id="limit"),
    ],
)
@pytest.mark.asyncio
async def test_modify_order_forwards_optional_trigger_price(
    order_requests,
    quantity: str | None,
    price: str | None,
    trigger_price: str | None,
) -> None:
    """
    Preserve supplied amendment values and omit absent fields.
    """
    client, requests = order_requests
    await client.request_instruments(BybitProductType.LINEAR)
    kwargs = {}
    expected = {"category": "linear", "symbol": "ETHUSDT", "orderId": "test-order-1"}

    if quantity is not None:
        kwargs["quantity"] = Quantity.from_str(quantity)
        expected["qty"] = quantity

    if price is not None:
        kwargs["price"] = Price.from_str(price)
        expected["price"] = price

    if trigger_price is not None:
        kwargs["trigger_price"] = Price.from_str(trigger_price)
        expected["triggerPrice"] = trigger_price

    with pytest.raises(ValueError, match="Bybit error 10001: captured order"):
        await client.modify_order(
            AccountId("BYBIT-001"),
            BybitProductType.LINEAR,
            InstrumentId.from_str("ETHUSDT-LINEAR.BYBIT"),
            venue_order_id=VenueOrderId("test-order-1"),
            **kwargs,
        )

    assert requests == [expected]


@pytest.mark.parametrize(
    "order_requests",
    ["http_get_instruments_option_eth_price_steps.json"],
    indirect=True,
)
@pytest.mark.parametrize("create", [True, False], ids=["create", "amend"])
@pytest.mark.parametrize(
    ("price", "sent", "reason"),
    [
        pytest.param("4.79", True, "Bybit error 10001: captured order", id="fine-band"),
        pytest.param("5.01", False, "must be a multiple of tick size 0.1", id="off-grid"),
    ],
)
@pytest.mark.asyncio
async def test_option_order_uses_price_steps(
    order_requests,
    create: bool,
    price: str,
    sent: bool,
    reason: str,
) -> None:
    """
    Apply cached option price bands and preserve valid prices on the wire.
    """
    client, requests = order_requests
    product = BybitProductType.OPTION
    (instrument,) = await client.request_instruments(product, base_coin="ETH")
    account_id = AccountId("BYBIT-001")
    order_price = Price.from_str(price)
    expected = {"category": "option", "symbol": "ETH-24SEP27-7000-C-USDT", "price": price}
    if create:
        expected.update(
            {
                "side": "Buy",
                "orderType": "Limit",
                "qty": "0.5",
                "timeInForce": "GTC",
                "orderLinkId": "option-test-create",
            },
        )
        with pytest.raises(ValueError, match=reason):
            await client.submit_order(
                account_id,
                product,
                instrument.id,
                ClientOrderId("option-test-create"),
                OrderSide.BUY,
                OrderType.LIMIT,
                Quantity.from_str("0.5"),
                time_in_force=TimeInForce.GTC,
                price=order_price,
            )
    else:
        expected["orderId"] = "option-test-amend"
        with pytest.raises(ValueError, match=reason):
            await client.modify_order(
                account_id,
                product,
                instrument.id,
                venue_order_id=VenueOrderId("option-test-amend"),
                price=order_price,
            )

    assert instrument.id == InstrumentId.from_str("ETH-24SEP27-7000-C-USDT-OPTION.BYBIT")
    assert instrument.price_precision == 2
    assert str(instrument.price_increment) == "0.10"
    assert instrument.info["tick_size_steps"] == [
        {"min": "0", "max": "5", "tickSize": "0.01"},
        {"min": "5", "max": "", "tickSize": "0.1"},
    ]
    assert requests == ([expected] if sent else [])
