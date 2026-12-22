#!/usr/bin/env python3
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
Backtest a tokenized stock perpetual with market impact modeled from Aperiodic data.

Load three months of hourly history, then run the same strategy at three order sizes
with the default fill model and with a fill model that charges more for larger orders.

"""

import asyncio
import os
from bisect import bisect_right
from datetime import UTC
from datetime import datetime
from decimal import ROUND_CEILING
from decimal import ROUND_FLOOR
from decimal import Decimal
from getpass import getpass
from itertools import pairwise
from statistics import median
from typing import NamedTuple
from typing import cast

from nautilus_trader.adapters.aperiodic import AperiodicDataClientConfig
from nautilus_trader.adapters.aperiodic import AperiodicDataLoader
from nautilus_trader.adapters.aperiodic import AperiodicDataset
from nautilus_trader.adapters.aperiodic import AperiodicSeries
from nautilus_trader.adapters.binance import BinanceDataClientConfig
from nautilus_trader.adapters.binance import BinanceInstrumentProviderConfig
from nautilus_trader.adapters.binance import BinanceProductType
from nautilus_trader.adapters.binance import load_binance_instruments
from nautilus_trader.backtest import BacktestEngine
from nautilus_trader.common import LogLevel
from nautilus_trader.config import BacktestEngineConfig
from nautilus_trader.config import LoggerConfig
from nautilus_trader.config import StrategyConfig
from nautilus_trader.core import dt_to_unix_nanos
from nautilus_trader.core import unix_nanos_to_iso8601
from nautilus_trader.execution import DefaultFillModel
from nautilus_trader.execution import FillModel
from nautilus_trader.execution import MakerTakerFeeModel
from nautilus_trader.model import AccountType
from nautilus_trader.model import BookOrder
from nautilus_trader.model import BookType
from nautilus_trader.model import CustomData
from nautilus_trader.model import InstrumentId
from nautilus_trader.model import LimitOrder
from nautilus_trader.model import MarketOrder
from nautilus_trader.model import Money
from nautilus_trader.model import OmsType
from nautilus_trader.model import OrderBook
from nautilus_trader.model import OrderFilled
from nautilus_trader.model import OrderSide
from nautilus_trader.model import PerpetualContract
from nautilus_trader.model import Price
from nautilus_trader.model import Quantity
from nautilus_trader.model import QuoteTick
from nautilus_trader.trading import Strategy


INSTRUMENT_ID = InstrumentId.from_str("TSLAUSDT-PERP.BINANCE")
EXCHANGE = "binance-futures"
SYMBOL = "perpetual-TSLA-USDT:USDT"
MONTH_STARTS = [datetime(2026, month, 1, tzinfo=UTC) for month in (7, 8, 9, 10)]
ORDER_NOTIONALS = [Decimal(10_000), Decimal(100_000), Decimal(1_000_000)]
STARTING_BALANCE = Money.from_str("10_000_000 USDT")
TAKER_FEE = Decimal("0.0005")
BPS = Decimal(10_000)
HOUR = 3_600_000_000_000


def hourly_series(dataset: AperiodicDataset) -> AperiodicSeries:
    """
    Select an hourly series on the arrival clock.
    """
    return AperiodicSeries(dataset, EXCHANGE, SYMBOL, "1h", "true")


class History(NamedTuple):
    """
    Group the hourly rows for each dataset.
    """

    l1_price: list[CustomData]
    flow: list[CustomData]
    impact: list[CustomData]
    slippage: list[CustomData]
    ohlcv: list[CustomData]


class ImpactFillModel(FillModel):
    """
    Move market order fills beyond the touch by the impact modeled from the last hour.
    """

    def __init__(self, impact: list[CustomData], slippage: list[CustomData]) -> None:
        """
        Index the measured coefficients by interval close.
        """
        self.closes = [row.ts_event for row in impact]
        self.lambdas = [measurement(row, "kyle_like_lambda") for row in impact]
        self.floors = [measurement(row, "slippage_bps_vwap") / BPS for row in slippage]

    def impact(self, ts: int, quantity: Decimal) -> Decimal:
        """
        Return the impact beyond the touch as a fraction of price.
        """
        last_closed = bisect_right(self.closes, ts) - 1
        if last_closed < 0:
            raise ValueError(f"No measured impact at or before {unix_nanos_to_iso8601(ts)}")
        return max(self.lambdas[last_closed] * quantity, self.floors[last_closed], Decimal(0))

    def get_orderbook_for_fill_simulation(  # ty: ignore[lost-keyword-for-regular-parameter]
        self,
        instrument: PerpetualContract,
        order: MarketOrder | LimitOrder,
        best_bid: Price | None,
        best_ask: Price | None,
    ) -> OrderBook | None:
        """
        Offer the whole of a market order at one price beyond the touch.
        """
        if not isinstance(order, MarketOrder):
            return None

        impact = self.impact(order.ts_init, order.quantity.as_decimal())
        if order.side == OrderSide.BUY:
            side, touch, move, rounding = OrderSide.SELL, best_ask, 1 + impact, ROUND_CEILING
        else:
            side, touch, move, rounding = OrderSide.BUY, best_bid, 1 - impact, ROUND_FLOOR

        if touch is None:
            return None

        # The engine skips fills at prices that are not a multiple of the tick
        tick = instrument.price_increment.as_decimal()
        rounded = (touch.as_decimal() * move / tick).to_integral_value(rounding) * tick
        if rounded <= 0:
            raise ValueError(f"An impact of {impact:.0%} leaves no price for {order.quantity}")
        price = Price.from_decimal_dp(rounded, instrument.price_precision)
        book = OrderBook(instrument.id, BookType.L2_MBP)
        level = BookOrder(side, price, order.quantity, order_id=1)
        book.add(level, flags=0, sequence=0, ts_event=order.ts_init)
        return book


def measurement(row: CustomData, field: str) -> Decimal:
    """
    Return a measured value, which Aperiodic leaves null when it cannot compute it.
    """
    value = row.data.fields[field]
    if value is None:
        raise ValueError(f"No {field} for the hour to {unix_nanos_to_iso8601(row.ts_event)}")
    return Decimal(value)


class TakerFlowConfig(StrategyConfig):
    """
    Configure the instrument and the notional value of each entry.
    """

    def __init__(self, *, instrument: PerpetualContract, notional: Decimal) -> None:
        """
        Set the instrument and entry notional.
        """
        super().__init__()
        self.instrument = instrument
        self.notional = notional


class TakerFlow(Strategy):
    """
    Hold a long position after each hour in which takers were net buyers.
    """

    def __init__(self, config: TakerFlowConfig) -> None:
        """
        Start without a position.
        """
        super().__init__(config)
        self.instrument = config.instrument
        self.notional = config.notional
        self.held: Quantity | None = None
        self.fills: list[tuple[OrderFilled, QuoteTick]] = []

    def on_start(self) -> None:
        """
        Subscribe to quotes and taker flow.
        """
        self.subscribe_quotes(self.instrument.id)
        self.subscribe_data(hourly_series(AperiodicDataset.FLOW).data_type())

    def on_data(self, data: CustomData) -> None:
        """
        Enter or exit when the sign of the net taker flow changes.
        """
        fields = data.data.fields
        net_buying = fields["taker_buy_volume"] > fields["taker_sell_volume"]

        if net_buying and self.held is None:
            contracts = self.notional / self.last_quote().ask_price.as_decimal()
            self.held = Quantity.from_decimal_dp(contracts, self.instrument.size_precision)
            self.submit_market(OrderSide.BUY, self.held)
        elif not net_buying and self.held is not None:
            quantity, self.held = self.held, None
            self.submit_market(OrderSide.SELL, quantity)

    def submit_market(self, side: OrderSide, quantity: Quantity) -> None:
        """
        Submit one market order.
        """
        order = self.order_factory.market(
            instrument_id=self.instrument.id,
            order_side=side,
            quantity=quantity,
        )
        self.submit_order(order)

    def last_quote(self) -> QuoteTick:
        """
        Return the most recent quote.
        """
        quote = self.cache.quote(self.instrument.id)
        if quote is None:
            raise RuntimeError(f"No quote for {self.instrument.id}")
        return quote

    def on_order_filled(self, event: OrderFilled) -> None:
        """
        Record each fill with the quote it executed against.
        """
        self.fills.append((event, self.last_quote()))


async def load_instrument() -> PerpetualContract:
    """
    Load the current contract definition from Binance's public endpoint.
    """
    instruments = await load_binance_instruments(
        BinanceDataClientConfig(
            product_type=BinanceProductType.USD_M,
            instrument_provider=BinanceInstrumentProviderConfig(
                load_all=False,
                load_ids=[str(INSTRUMENT_ID)],
            ),
        ),
    )

    if len(instruments) != 1:
        raise RuntimeError(f"Expected one Binance instrument for {INSTRUMENT_ID}")
    return cast("PerpetualContract", instruments[0])


async def load_history(api_key: str) -> History:
    """
    Request each dataset one month at a time.
    """
    loader = AperiodicDataLoader(AperiodicDataClientConfig(api_key=api_key))
    history = History([], [], [], [], [])
    first, last = dt_to_unix_nanos(MONTH_STARTS[0]), dt_to_unix_nanos(MONTH_STARTS[-1])
    closes = list(range(first + HOUR, last + HOUR, HOUR))

    for name, rows in history._asdict().items():
        series = hourly_series(getattr(AperiodicDataset, name.upper()))

        for start, end in pairwise(MONTH_STARTS):
            # Bounds select interval closes, so skip the close that belongs to the prior month
            first_close = dt_to_unix_nanos(start) + HOUR
            rows.extend(await loader.request_series(series, first_close, dt_to_unix_nanos(end)))

        if [row.ts_event for row in rows] != closes:
            raise ValueError(
                f"Expected {len(closes)} hours of {name} for {SYMBOL}, received {len(rows)}",
            )
    return history


def quotes_from_rows(instrument: PerpetualContract, rows: list[CustomData]) -> list[QuoteTick]:
    """
    Convert the last quote of each hour to a `QuoteTick`.
    """
    return [
        QuoteTick(
            instrument.id,
            Price.from_decimal_dp(measurement(row, "bid_price"), instrument.price_precision),
            Price.from_decimal_dp(measurement(row, "ask_price"), instrument.price_precision),
            Quantity.from_decimal_dp(measurement(row, "bid_amount"), instrument.size_precision),
            Quantity.from_decimal_dp(measurement(row, "ask_amount"), instrument.size_precision),
            row.ts_event,
            row.ts_init,
        )
        for row in rows
    ]


def run(
    instrument: PerpetualContract,
    history: History,
    fill_model: FillModel | DefaultFillModel,
    notional: Decimal,
) -> tuple[Decimal, list[tuple[OrderFilled, QuoteTick]]]:
    """
    Run the strategy once and return its net PnL and fills.
    """
    # The engine only logs an error raised in `on_data`, so reject null flow before the replay
    for row in history.flow:
        measurement(row, "taker_buy_volume")
        measurement(row, "taker_sell_volume")

    engine = BacktestEngine(
        BacktestEngineConfig(
            logging=LoggerConfig(stdout_level=LogLevel.WARNING),
            run_analysis=False,
        ),
    )

    try:
        engine.add_venue(
            venue=instrument.id.venue,
            oms_type=OmsType.NETTING,
            account_type=AccountType.MARGIN,
            starting_balances=[STARTING_BALANCE],
            book_type=BookType.L1_MBP,
            fill_model=fill_model,
            fee_model=MakerTakerFeeModel(maker_rate=Decimal(0), taker_rate=TAKER_FEE),
        )
        engine.add_instrument(instrument)
        engine.add_data(quotes_from_rows(instrument, history.l1_price))
        engine.add_data(history.flow)

        strategy = TakerFlow(TakerFlowConfig(instrument=instrument, notional=notional))
        engine.add_strategy(strategy)
        engine.run()

        unfilled = [order for order in engine.cache.orders() if not order.leaves_qty.is_zero()]
        if unfilled:
            raise RuntimeError(f"{len(unfilled)} orders did not fill, see the log")

        account = engine.cache.account_for_venue(instrument.id.venue)
        if account is None:
            raise RuntimeError(f"No account for {instrument.id.venue}")
        balance = account.balance_total(STARTING_BALANCE.currency)
        return balance.as_decimal() - STARTING_BALANCE.as_decimal(), strategy.fills
    finally:
        engine.dispose()


def beyond_touch_bps(fills: list[tuple[OrderFilled, QuoteTick]]) -> Decimal:
    """
    Return the notional-weighted distance of the fills beyond the touch.
    """
    cost = Decimal(0)
    traded = Decimal(0)

    for fill, quote in fills:
        price, quantity = fill.last_px.as_decimal(), fill.last_qty.as_decimal()
        if fill.order_side == OrderSide.BUY:
            touch = quote.ask_price.as_decimal()
            cost += (price - touch) * quantity
        else:
            touch = quote.bid_price.as_decimal()
            cost += (touch - price) * quantity
        traded += touch * quantity
    return cost / traded * BPS


def main() -> None:
    """
    Compare the default and custom fill models at each order size.
    """
    api_key = os.environ.get("APERIODIC_API_KEY") or getpass("Aperiodic API key: ")
    print(f"Loading history for {INSTRUMENT_ID}")
    instrument = asyncio.run(load_instrument())
    history = asyncio.run(load_history(api_key))
    volume = median(measurement(row, "volume_notional") for row in history.ohlcv)
    print(f"Loaded {len(history.l1_price)} hours")
    print(f"Median hourly volume: {volume:,.0f} USDT")
    for notional in ORDER_NOTIONALS:
        print(f"\nOrder notional: {notional:,} USDT ({notional / volume:.0%} of median volume)")
        for name, fill_model in [
            ("Default", DefaultFillModel()),
            ("Custom", ImpactFillModel(history.impact, history.slippage)),
        ]:
            pnl, fills = run(instrument, history, fill_model, notional)
            orders = len({fill.client_order_id for fill, _ in fills})
            impact = beyond_touch_bps(fills)
            print(f"  {name:8}  {orders} orders  {impact:6.2f} bps  net PnL {pnl:>14,.0f} USDT")


if __name__ == "__main__":
    main()
