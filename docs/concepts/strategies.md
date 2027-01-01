# Strategies

A strategy inherits the `Strategy` class and implements the methods its logic requires.
`Strategy` builds on `DataActor` and adds order management.

**Capabilities**:

- Historical data requests.
- Live data feed subscriptions.
- Setting time alerts or timers.
- Cache access.
- Portfolio access.
- Creating and managing orders and positions.

:::tip
Review the [Actors](actors.md) guide before developing a strategy. It covers the subscription,
request, and callback behavior a strategy inherits.
:::

Add strategies to a Nautilus system in any [environment context](architecture.md#environment-contexts). They
start sending commands and receiving events based on their logic as soon as the system starts. Data ingest,
event handling, and order management support any strategy type, including directional, momentum, re-balancing,
pairs, and market making.

A Nautilus trading strategy has two main parts:

- The strategy implementation itself, defined by inheriting the `Strategy` class.
- The *optional* strategy configuration, defined by inheriting the `StrategyConfig` class.

:::note
The same strategy source can run in backtest and live environments. Live execution still introduces
venue, transport, timing, persistence, external-activity, and reconciliation behavior that a
simulation may not reproduce. See
[Backtest and live differences](live.md#backtest-and-live-differences).
:::

See the [`Strategy` API Reference](/docs/python-api-latest/trading.html) for all available methods.

:::info[Rust implementation]
Rust strategy authors implement the `DataActor` callbacks they need and use `nautilus_strategy!` to generate
the `Strategy` implementation. They then call facade methods such as `clock()`, `cache()`, `order()`, and
`portfolio()` on `self`.

`DataActorNative` is native-only access to runtime wiring and actor-core state. `StrategyNative` exposes
borrowed strategy state such as order factory, order manager, and portfolio access. Import them only for
same-binary performance paths or internal runtime wiring.
:::

## Strategy implementation

A strategy can inherit `Strategy.__init__` directly. If you define your own constructor, call
`super().__init__()`. The base initializer stores a weak reference to the Python instance for event
dispatch and derives the initial actor ID from the class name and order ID tag if you omit `strategy_id`.
The trader stores the instance reference again during registration.

```python
from nautilus_trader.trading import Strategy


class MyStrategy(Strategy):
    def __init__(self) -> None:
        super().__init__()
```

From here, you can implement handlers as necessary to perform actions based on state transitions
and events.

:::warning
`clock`, `cache`, `portfolio`, and `order_factory` raise a `RuntimeError` until the strategy is
registered with a trader, which happens after `__init__` returns. Initialize plain state in the
constructor and do system work in `on_start()`.
:::

### Handlers

Handlers are methods on the `Strategy` class that perform actions based on events or state changes.
These methods use the `on_*` prefix. Implement any or all of them as your strategy requires.

Multiple handlers exist for similar event types to give you control over granularity.
Respond to a specific event with a dedicated handler, or use a generic handler for a range
of related events (using typical switch statement logic).
The system calls handlers in sequence from **most specific to most general**. During queued delivery,
Python rechecks the strategy's lifecycle before calling the aggregate order or position handler.
If the specific handler stops the strategy, Python skips the aggregate handler for that event, even if
the strategy resumes in the meantime. Native Rust strategies still call the aggregate handler in this case.

The strategy must be `RUNNING` when it starts handling subscribed data, order events, or position events.
Messages that arrive in any other state are logged but not passed to your handlers. Request
responses are not gated this way: an `on_historical_*` handler still runs if its response lands
after the strategy stops.

During a backtest or live run, the system queues handler calls and delivers them in publication
order at boundary points. A handler can therefore read cache state that is newer than its event.
See [Callback Queueing](callback_queueing.md).

#### Stateful actions

Lifecycle state changes trigger these handlers. Recommendations:

- Use the `on_start` method to initialize your strategy (for example, fetch instruments, subscribe to data).
- Use the `on_stop` method for cleanup tasks (for example, cancel open orders, close open positions,
  unsubscribe from data).

The trader starts [execution algorithms](execution/algorithms.md#lifecycle) before `on_start`.
During normal shutdown, it keeps them running through `on_stop`, even if a [managed market exit](#market-exit)
delays that callback.

Don't rely on an order callback to confirm a command sent from `on_stop`. During
[live shutdown](live.md#submission-recovery-at-shutdown), dispatch to an algorithm doesn't guarantee
delivery to the venue.

```python
def on_start(self) -> None: ...
def on_stop(self) -> None: ...
def on_resume(self) -> None: ...
def on_reset(self) -> None: ...
def on_dispose(self) -> None: ...
def on_degrade(self) -> None: ...
def on_fault(self) -> None: ...
def on_save(self) -> dict[str, bytes]: ...
def on_load(self, state: dict[str, bytes]) -> None: ...
```

Use `on_save` to return the strategy state to persist and `on_load` to restore it.

#### System and time events

Subscribe to [system events](events/index.md#system-events) to observe component lifecycle changes,
queue pressure, or socket connectivity. [Timers and alerts](#clock-and-timers) use `on_time_event`
as the default handler.

```python
from nautilus_trader.common import ComponentStateChanged
from nautilus_trader.common import QueueStateChanged
from nautilus_trader.common import SocketStateChanged
from nautilus_trader.common import TimeEvent


def on_component_state(self, event: ComponentStateChanged) -> None: ...
def on_queue_state(self, event: QueueStateChanged) -> None: ...
def on_socket_state(self, event: SocketStateChanged) -> None: ...
def on_time_event(self, event: TimeEvent) -> None: ...
```

#### Data handling

These handlers receive data updates, including built-in market data and custom user-defined data.

```python
from collections.abc import Sequence
from typing import Any

from nautilus_trader.common import DataResponse
from nautilus_trader.common import Signal
from nautilus_trader.model import Bar
from nautilus_trader.model import CustomData
from nautilus_trader.model import FundingRateUpdate
from nautilus_trader.model import IndexPriceUpdate
from nautilus_trader.model import InstrumentClose
from nautilus_trader.model import InstrumentStatus
from nautilus_trader.model import MarkPriceUpdate
from nautilus_trader.model import OptionChainSlice
from nautilus_trader.model import OptionGreeks
from nautilus_trader.model import OrderBook
from nautilus_trader.model import OrderBookDelta
from nautilus_trader.model import OrderBookDeltas
from nautilus_trader.model import OrderBookDepth
from nautilus_trader.model import QuoteTick
from nautilus_trader.model import TradeTick


def on_book_deltas(self, deltas: OrderBookDeltas) -> None: ...
def on_book_depth(self, depth: OrderBookDepth) -> None: ...
def on_book(self, order_book: OrderBook) -> None: ...
def on_quote(self, tick: QuoteTick) -> None: ...
def on_trade(self, tick: TradeTick) -> None: ...
def on_bar(self, bar: Bar) -> None: ...
def on_mark_price(self, mark_price: MarkPriceUpdate) -> None: ...
def on_index_price(self, index_price: IndexPriceUpdate) -> None: ...
def on_funding_rate(self, funding_rate: FundingRateUpdate) -> None: ...
def on_instrument(self, instrument: Any) -> None: ...
def on_instrument_status(self, data: InstrumentStatus) -> None: ...
def on_instrument_close(self, data: InstrumentClose) -> None: ...
def on_option_greeks(self, greeks: OptionGreeks) -> None: ...
def on_option_chain(self, chain: OptionChainSlice) -> None: ...
def on_historical_data(self, data: CustomData | Sequence[CustomData]) -> None: ...
def on_historical_book_deltas(self, deltas: Sequence[OrderBookDelta]) -> None: ...
def on_historical_book_depth(self, depths: Sequence[OrderBookDepth]) -> None: ...
def on_historical_quotes(self, quotes: Sequence[QuoteTick]) -> None: ...
def on_historical_trades(self, trades: Sequence[TradeTick]) -> None: ...
def on_historical_bars(self, bars: Sequence[Bar]) -> None: ...
def on_historical_mark_prices(self, mark_prices: Sequence[MarkPriceUpdate]) -> None: ...
def on_historical_index_prices(self, index_prices: Sequence[IndexPriceUpdate]) -> None: ...
def on_historical_funding_rates(self, rates: Sequence[FundingRateUpdate]) -> None: ...
def on_data_response(self, response: DataResponse) -> None: ...
def on_data(self, data: CustomData) -> None: ...
def on_signal(self, signal: Signal) -> None: ...
```

Subscribed updates and request responses reach different handlers. See
[Actors: callback handlers](actors.md#callback-handlers) for the operation-to-handler mapping.
Use [`on_data_response`](actors.md#historical-completion) to check completion and failure even when
a response has no payload for a typed handler.

#### Order management

These handlers receive events related to orders.
`OrderEvent` type messages are passed to handlers in the following sequence:

1. Specific handler (for example, `on_order_accepted`, `on_order_rejected`, etc.)
2. `on_order_event(...)`

```python
from typing import Any

from nautilus_trader.model import OrderAccepted
from nautilus_trader.model import OrderCanceled
from nautilus_trader.model import OrderCancelDenied
from nautilus_trader.model import OrderCancelRejected
from nautilus_trader.model import OrderDenied
from nautilus_trader.model import OrderEmulated
from nautilus_trader.model import OrderExpired
from nautilus_trader.model import OrderFilled
from nautilus_trader.model import OrderFillVoided
from nautilus_trader.model import OrderInitialized
from nautilus_trader.model import OrderModifyDenied
from nautilus_trader.model import OrderModifyRejected
from nautilus_trader.model import OrderPendingCancel
from nautilus_trader.model import OrderPendingUpdate
from nautilus_trader.model import OrderRejected
from nautilus_trader.model import OrderReleased
from nautilus_trader.model import OrderSubmitted
from nautilus_trader.model import OrderTriggered
from nautilus_trader.model import OrderUpdated


def on_order_initialized(self, event: OrderInitialized) -> None: ...
def on_order_denied(self, event: OrderDenied) -> None: ...
def on_order_emulated(self, event: OrderEmulated) -> None: ...
def on_order_released(self, event: OrderReleased) -> None: ...
def on_order_submitted(self, event: OrderSubmitted) -> None: ...
def on_order_rejected(self, event: OrderRejected) -> None: ...
def on_order_accepted(self, event: OrderAccepted) -> None: ...
def on_order_canceled(self, event: OrderCanceled) -> None: ...
def on_order_expired(self, event: OrderExpired) -> None: ...
def on_order_triggered(self, event: OrderTriggered) -> None: ...
def on_order_pending_update(self, event: OrderPendingUpdate) -> None: ...
def on_order_pending_cancel(self, event: OrderPendingCancel) -> None: ...
def on_order_modify_denied(self, event: OrderModifyDenied) -> None: ...
def on_order_cancel_denied(self, event: OrderCancelDenied) -> None: ...
def on_order_modify_rejected(self, event: OrderModifyRejected) -> None: ...
def on_order_cancel_rejected(self, event: OrderCancelRejected) -> None: ...
def on_order_updated(self, event: OrderUpdated) -> None: ...
def on_order_filled(self, event: OrderFilled) -> None: ...
def on_order_fill_voided(self, event: OrderFillVoided) -> None: ...
def on_order_event(self, event: Any) -> None: ...
```

:::note
The Python API does not export an `OrderEvent` base type. Both handlers receive the same event
as separate Python objects of the concrete type, such as `OrderAccepted`. Use `event_id` to match them.
:::

#### Position management

For `PositionOpened`, `PositionChanged`, and `PositionClosed`, the strategy calls these handlers in order:

1. Specific handler (for example, `on_position_opened`, `on_position_changed`, etc.)
2. `on_position_event(...)`

```python
from typing import Any

from nautilus_trader.model import PositionChanged
from nautilus_trader.model import PositionClosed
from nautilus_trader.model import PositionOpened


def on_position_opened(self, event: PositionOpened) -> None: ...
def on_position_changed(self, event: PositionChanged) -> None: ...
def on_position_closed(self, event: PositionClosed) -> None: ...
def on_position_event(self, event: Any) -> None: ...
```

The Python API does not export a `PositionEvent` base type, so `on_position_event(...)` receives
the concrete event object. `PositionAdjusted` bypasses both handlers. Read `position.adjustments()`
to inspect [position adjustments](positions.md#position-adjustments).

Use `on_time_event()` for timer events, `on_order_event()` for aggregate order events, and
`on_position_event()` for aggregate position events. The Python API does not expose a generic
`on_event()` hook.

#### Handler example

This `on_start` implementation from the example EMA cross strategy shows:

- Indicators being registered to receive bar updates.
- Historical data being requested (to hydrate the indicators).
- Live data being subscribed to.

The cache check matters in live trading. Direct subscriptions assume the instrument was
loaded by the instrument provider config or by an earlier instrument request.

```python
def on_start(self) -> None:
    """
    Actions to be performed on strategy start.
    """
    self.instrument = self.cache.instrument(self.instrument_id)
    if self.instrument is None:
        self.log.error(f"Could not find instrument for {self.instrument_id}")
        self.stop()  # Transitions strategy to STOPPED state
        return

    # Register the indicators for updating
    self.register_indicator_for_bars(self.bar_type, self.fast_ema)
    self.register_indicator_for_bars(self.bar_type, self.slow_ema)

    # Get historical data and subscribe to live data
    self.request_bars(self.bar_type, params={"update_subscriptions": True})
    self.subscribe_bars(self.bar_type)
    self.subscribe_quotes(self.instrument_id)
```

Registered indicators receive the bars from a request response before `on_historical_bars()` runs,
so a request hydrates them. With `update_subscriptions`, live bars that arrive before the response
wait until it completes, so the indicators read the history first. See
[Actors: live bars during bar requests](actors.md#live-bars-during-bar-requests).
Check `indicators_initialized()` before acting on indicator values.

### Clock and timers

Strategies use a `Clock` to create timestamps and schedule time alerts or timers that trigger `TimeEvent`s.

See the [`Clock` API Reference](/docs/python-api-latest/common.html) for all available methods.

#### Current timestamps

Two common ways to get current timestamps are shown below.

To get the current UTC timestamp as a tz-aware `datetime`:

```python
from datetime import datetime


now: datetime = self.clock.utc_now()
```

To get the current UTC timestamp as nanoseconds since the UNIX epoch:

```python
unix_nanos: int = self.clock.timestamp_ns()
```

#### Time alerts

Time alerts dispatch a `TimeEvent` to the `on_time_event` handler at the specified alert time. In live
trading, scheduling and queued work can delay delivery. The alert time is not a latency guarantee.

This example sets a time alert to trigger one minute from the current time:

```python
from datetime import timedelta

# Fire a TimeEvent one minute from now
self.clock.set_time_alert(
    name="MyTimeAlert1",
    alert_time=self.clock.utc_now() + timedelta(minutes=1),
)
```

#### Timers

Continuous timers generate a `TimeEvent` at regular intervals until they expire or are canceled.

This example sets a timer to fire once per minute. The timer starts immediately and its first event fires one
interval later. Pass `fire_immediately=True` to fire at the start time instead:

```python
from datetime import timedelta

# Fire a TimeEvent every minute
self.clock.set_timer(
    name="MyTimer1",
    interval=timedelta(minutes=1),
)
```

Live fixed-duration timers move an overdue first event to the current time, except at an inclusive stop
boundary. They then catch up ticks delayed by the runtime.

Pass a `callback` to route `TimeEvent` objects to your own method rather than `on_time_event`. Timer
names share the clock namespace, so use names unique to the component. See
[Actors: timers and alerts](actors.md#timers-and-alerts).

#### Calendar timers

Use `set_timer_zoned()` for recurring local times. Pass a positive span string, such as `"1d"` or `"P1M"`, and
a timezone-aware start datetime. `zoneinfo.ZoneInfo` follows DST changes. `datetime.timezone` keeps a fixed
offset. This example fires at 09:30 in New York, starting tomorrow:

```python
from datetime import timedelta
from zoneinfo import ZoneInfo

start = self.clock.utc_now().astimezone(ZoneInfo("America/New_York"))
start = start.replace(hour=9, minute=30, second=0, microsecond=0) + timedelta(days=1)

self.clock.set_timer_zoned(
    name="NewYorkMorning",
    interval="1d",
    start_time=start,
    allow_past=False,
    fire_immediately=True,
)
```

The first event defaults to one interval after `start_time`. `fire_immediately=True` includes the start. With
`allow_past=False`, the first event must not be in the past. Stop times are inclusive. Cancellation stops
subsequent events.

Days, weeks, months, and years follow the local calendar. Hour and shorter units measure elapsed time. At
09:30 in New York, `"1d"` events are 23 hours apart when DST starts and 25 hours apart when it ends. With
`"24h"`, events stay 24 hours apart and their local time changes by an hour.

Choose an existing local start. DST gaps at the start are not validated. For an ambiguous start, `fold`
selects the occurrence. Recurrence stays anchored to that start, so month-end clamping and DST adjustments do
not shift later deadlines. Later gaps shift forward by the gap. Folds use the first occurrence.

In live trading, `set_timer_zoned()` fires the next pending occurrence immediately if overdue, using its
scheduled timestamp, then resumes at the first deadline after now. Virtual clocks emit each due occurrence
during advancement. Event timestamps stay UTC UNIX nanoseconds.

:::info[Rust implementation]
Use `ClockApi::set_timer_zoned()` in Rust strategies. With a raw `Clock`, pass
`Arc::new(CalendarSchedule::new(&start_time, span)?)` to `set_timer_schedule()`. The schedule implements
`TimerSchedule` and supplies UTC deadlines. Clocks and timers own delivery and cancellation.
:::

### Cache access

The trader's central `Cache` stores data and execution objects (orders, positions, etc).
Many methods are available with filtering. Here are some basic use cases.

#### Fetching data

The following example fetches data from the cache (assuming some instrument ID attribute is assigned).
These methods return `None` if the requested data is not available.

```python
last_quote = self.cache.quote(self.instrument_id)
last_trade = self.cache.trade(self.instrument_id)
last_bar = self.cache.bar(bar_type)
```

#### Fetching execution objects

The following example shows how individual order and position objects can be fetched from the cache:

```python
order = self.cache.order(client_order_id)
position = self.cache.position(position_id)
```

See the [`Cache` API Reference](/docs/python-api-latest/cache.html) for all available methods.

### Portfolio access

The trader's central `Portfolio` provides account and positional information.
The following shows a general outline of available methods.

#### Account and positional information

```python
import decimal
import typing

from nautilus_trader.model import AccountId
from nautilus_trader.model import Currency
from nautilus_trader.model import InstrumentId
from nautilus_trader.model import Money
from nautilus_trader.model import Price
from nautilus_trader.model import Venue


def account(
    self,
    venue: Venue | None = None,
    account_id: AccountId | None = None,
) -> typing.Any | None: ...


def balances_locked(
    self,
    venue: Venue | None = None,
    account_id: AccountId | None = None,
) -> dict[Currency, Money] | None: ...
def instrument_initial_margins(
    self,
    venue: Venue | None = None,
    account_id: AccountId | None = None,
) -> dict[InstrumentId, Money] | None: ...
def instrument_maintenance_margins(
    self,
    venue: Venue | None = None,
    account_id: AccountId | None = None,
) -> dict[InstrumentId, Money] | None: ...
def unrealized_pnls(
    self,
    venue: Venue | None = None,
    account_id: AccountId | None = None,
    target_currency: Currency | None = None,
) -> dict[Currency, Money]: ...
def realized_pnls(
    self,
    venue: Venue | None = None,
    account_id: AccountId | None = None,
    target_currency: Currency | None = None,
) -> dict[Currency, Money]: ...
def total_pnls(
    self,
    venue: Venue | None = None,
    account_id: AccountId | None = None,
    target_currency: Currency | None = None,
) -> dict[Currency, Money]: ...
def net_exposures(
    self,
    venue: Venue | None = None,
    account_id: AccountId | None = None,
    target_currency: Currency | None = None,
) -> dict[Currency, Money] | None: ...


def unrealized_pnl(
    self,
    instrument_id: InstrumentId,
    price: Price | None = None,
    account_id: AccountId | None = None,
    target_currency: Currency | None = None,
) -> Money | None: ...
def realized_pnl(
    self,
    instrument_id: InstrumentId,
    account_id: AccountId | None = None,
    target_currency: Currency | None = None,
) -> Money | None: ...
def total_pnl(
    self,
    instrument_id: InstrumentId,
    price: Price | None = None,
    account_id: AccountId | None = None,
    target_currency: Currency | None = None,
) -> Money | None: ...
def net_exposure(
    self,
    instrument_id: InstrumentId,
    price: Price | None = None,
    account_id: AccountId | None = None,
    target_currency: Currency | None = None,
) -> Money | None: ...
def net_position(
    self,
    instrument_id: InstrumentId,
    account_id: AccountId | None = None,
) -> decimal.Decimal: ...


def is_net_long(self, instrument_id: InstrumentId, account_id: AccountId | None = None) -> bool: ...
def is_net_short(
    self, instrument_id: InstrumentId, account_id: AccountId | None = None
) -> bool: ...
def is_net_flat(self, instrument_id: InstrumentId, account_id: AccountId | None = None) -> bool: ...
def is_completely_net_flat(self, account_id: AccountId | None = None) -> bool: ...
```

If both `venue` and `account_id` are supplied, they must resolve to the same account, otherwise the query
raises `ValueError`. The Portfolio exposes queries to strategies. Engine commands stay internal to the Rust
runtime.

See the [`Portfolio` API Reference](/docs/python-api-latest/portfolio.html) for all available methods.

#### Reports and analysis

Use `Portfolio.statistics()` and `Portfolio.snapshots(account_id)` for performance analysis. See the
[Analysis API Reference](/docs/python-api-latest/analysis.html) and
[Portfolio statistics](portfolio.md#portfolio-statistics) guide. The
[Portfolio](portfolio.md) guide also covers equity, mark-to-market valuation, and multi-account
query scope.

### Trading commands

The following trading commands are available for order management.
See also the [Execution](execution/) guide for the full flow through the system.

#### Submitting orders

Use `self.order_factory` to create orders or call a concrete order constructor such as `LimitOrder(...)`.

The strategy routes an order with an `emulation_trigger` to the `OrderEmulator` first. Otherwise,
it sends the order to the `ExecutionAlgorithm` selected by `exec_algorithm_id`, or to the `RiskEngine`
if the order has no algorithm ID. Every order in a list must be `INITIALIZED`. An emulation trigger
on any member takes precedence over the first order's algorithm ID.
See [Execution flow](execution/index.md#execution-flow).

This example submits a `LIMIT` BUY order for emulation (see [Emulated Orders](orders/emulated.md)):

```python
from nautilus_trader.model import LimitOrder
from nautilus_trader.model import OrderSide
from nautilus_trader.model import TriggerType


def buy(self) -> None:
    order: LimitOrder = self.order_factory.limit(
        instrument_id=self.instrument_id,
        order_side=OrderSide.BUY,
        quantity=self.instrument.make_qty(self.trade_size),
        price=self.instrument.make_price(5000.00),
        emulation_trigger=TriggerType.LAST_PRICE,
    )

    self.submit_order(order)
```

:::info
You can specify both order emulation and an execution algorithm. In this case, the order is
first sent to the `OrderEmulator`, and upon release is then routed to the `ExecutionAlgorithm`.
:::

This example submits a `MARKET` BUY order to a TWAP execution algorithm:

```python
from nautilus_trader.model import ExecAlgorithmId
from nautilus_trader.model import MarketOrder
from nautilus_trader.model import OrderSide
from nautilus_trader.model import TimeInForce


def buy(self) -> None:
    order: MarketOrder = self.order_factory.market(
        instrument_id=self.instrument_id,
        order_side=OrderSide.BUY,
        quantity=self.instrument.make_qty(self.trade_size),
        time_in_force=TimeInForce.FOK,
        exec_algorithm_id=ExecAlgorithmId("TWAP"),
        exec_algorithm_params={"horizon_secs": "20", "interval_secs": "2.5"},
    )

    self.submit_order(order)
```

See [Execution algorithms](execution/algorithms.md) for TWAP parameter rules and spawned-order
behavior.

#### Canceling orders

Orders can be canceled individually, as a batch, or all orders for an instrument (with an optional side filter).

The strategy skips closed orders and orders already pending cancel when it processes a targeted
cancel. It logs a warning for each skipped order.
An eligible order enters `PENDING_CANCEL` unless it is [active locally](orders/index.md#terminology).

Routing depends on the command and on the state of each order:

- `cancel_order(...)` routes emulated orders to the `OrderEmulator`. An assigned `ExecutionAlgorithm`
  handles the cancel only while the order is active locally and still awaits dispatch to an execution
  client. Other cancels go to the `ExecutionEngine`.
- `cancel_all_orders(...)` cancels each matching order associated with the strategy by default. Each
  order follows the same routing as `cancel_order(...)`. If individual cancellations fail, the method
  attempts the remaining orders, then raises `RuntimeError` containing all cancellation errors.
- `cancel_orders(...)` requires a nonempty batch. It sends one `BatchCancelOrders` command to the
  `ExecutionEngine` if any orders remain eligible.

After sending an individual cancel, the strategy cancels the [managed GTD expiry](#managed-gtd-expiry)
alert if the cache still marks the order pending cancel locally.

The following shows how to cancel an individual order:

```python
self.cancel_order(order.client_order_id)
```

The following shows how to cancel a batch of orders. Each order in the batch must be for the same instrument,
and the batch must not include emulated or local orders:

```python
from nautilus_trader.model import ClientOrderId


client_order_ids: list[ClientOrderId] = [
    order1.client_order_id,
    order2.client_order_id,
    order3.client_order_id,
]
self.cancel_orders(client_order_ids)
```

The following shows how to cancel all orders:

```python
self.cancel_all_orders(self.instrument_id)
```

:::warning
Pass `strategy_only=False` to use the broad cancellation path. The strategy sends one `CancelAllOrders`
command even when its cache has no matching order. The execution engine resolves one execution client and
account, then routes venue, emulated, and execution-algorithm cancellation within that boundary.

Matching orders associated with other strategies may be canceled, but orders assigned to other execution
clients stay untouched. Use broad mode only when that cross-strategy scope is intended. See
[Cancel-all routing](execution/index.md#cancel-all-routing) for the complete flow and client-selection rules.
:::

#### Modifying orders

Orders can be modified individually when emulated, or *open* on a venue (if supported).

After validating the requested changes, the strategy skips closed orders and orders pending cancel
and logs a warning. An eligible order enters `PENDING_UPDATE` unless it is active locally.

:::warning
`modify_order(...)` raises `RuntimeError` when all supplied values are absent or unchanged.
A strategy can resend the same quantity while the order is `PENDING_UPDATE`.
These checks run before the closed-order and pending-cancel checks.
:::

A `ModifyOrder` command is first routed as follows:

- If the order is emulated, the strategy sends the command to the `OrderEmulator` first.
- An assigned `ExecutionAlgorithm` handles the modification only while the order is active locally
  and still awaits dispatch to an execution client.
- Other modifications go to the `RiskEngine`.

:::info
An `ExecutionAlgorithm` refuses a `ModifyOrder` for a primary order that is still active locally, and logs a
warning without emitting an event. The algorithm's schedule is keyed to the quantity it computed, so applying
the modification in place would break that state. The primary order is left unchanged.
:::

This example modifies the size of a `LIMIT` BUY order that is *open* on a venue:

```python
from nautilus_trader.model import Quantity


new_quantity: Quantity = Quantity.from_int(5)
self.modify_order(order.client_order_id, quantity=new_quantity)
```

:::info
The price and trigger price can also be modified (when emulated or supported by a venue).
:::

Use `modify_orders(...)` to send several modifications as a single `BatchModifyOrders` command to the
`RiskEngine`. As with a batch cancel, each order must be for the same instrument, and the batch must not
include emulated or local orders. Supply at least one update. The strategy rejects the batch if
any order is closed, pending cancel, or has no changed value. The single-order exception for an
unchanged quantity during `PENDING_UPDATE` does not apply to a batch.

#### Market exit

The `market_exit()` method provides a graceful way to exit all positions and cancel all orders for a strategy.
The strategy stays running after the exit completes, allowing you to re-enter positions later if desired.

```python
self.market_exit()
```

The call logs a warning and returns without effect if the strategy is not `RUNNING`, or if an exit
is already in progress.

The market exit process:

1. Calls `on_market_exit()`.
2. Cancels all open, in-flight, emulated, and active-local orders for the strategy, including initialized and
   released orders.
3. Closes all open positions with market orders tagged `MARKET_EXIT`.
1. Periodically checks (at `market_exit_interval_ms`) until all orders resolve and positions close. When the
   number of working orders is zero, it re-submits a closing order for any position still open.
5. Calls `post_market_exit()` once flat, or after `market_exit_max_attempts` is reached, logging the
   orders and positions still outstanding.

Two hooks are available for custom logic:

- `on_market_exit()`: called when the exit process begins.
- `post_market_exit()`: called when the exit process completes.

```python
class MyStrategy(Strategy):
    def on_market_exit(self) -> None:
        self.log.info("Beginning market exit...")

    def post_market_exit(self) -> None:
        self.log.info("Market exit complete")
```

During a market exit, non-reduce-only orders are automatically denied with the reason
`MARKET_EXIT_IN_PROGRESS`. The exit's own closing orders pass through because they carry the `MARKET_EXIT`
tag. For order lists, if any order in the list is non-reduce-only, the entire list is denied to preserve list
semantics (for example, bracket orders with interdependencies).

To check if an exit is in progress (for example, to skip order submission logic), use `is_exiting()`:

```python
def on_quote(self, tick: QuoteTick) -> None:
    if self.is_exiting():
        return  # Skip order logic during exit
    # ... normal order logic
```

To enable a market exit when the strategy stops, set `manage_stop=True`:

```python
config = StrategyConfig(manage_stop=True)
```

With this option, calling `stop()` first performs a market exit, then stops the strategy
once flat or once `market_exit_max_attempts` is reached. Reaching the attempt limit can leave
orders or positions outstanding.

At the end of a backtest, the engine advances simulated time to process component timers and
delayed orders while a managed stop is pending. If the strategy hasn't stopped within
`delay_post_stop`, the engine forces it to stop and reports a shutdown error. The engine processes any remaining
delayed orders together at their latest arrival time, which can extend the backtest past that deadline.

Market data replay ends at the cutoff. If shutdown crosses a funding payment or instrument expiry
after that cutoff, the results may omit it. To include a scheduled event in your results, run the
backtest through the event before requesting shutdown.

Configuration options in `StrategyConfig`:

- `manage_stop` (default: `False`): if `True`, `stop()` performs a market exit before stopping.
- `market_exit_interval_ms` (default: `100`): interval between exit completion checks.
- `market_exit_max_attempts` (default: `100`): maximum checks before completing the exit.
- `market_exit_time_in_force` (default: `GTC`): time in force for closing market orders.
- `market_exit_reduce_only` (default: `True`): if closing market orders should be reduce only.

#### Closing positions

Use `close_position(...)` and `close_all_positions(...)` to flatten without running the full market
exit process. Both submit closing market orders and leave the strategy free to submit new orders.
See the [Execution](execution/) guide.

## Strategy configuration

A separate configuration class gives full flexibility over where and how a strategy
is instantiated. Configurations serialize over the wire, enabling distributed backtesting
and remote live trading.

This is opt-in. You can skip configuration and pass parameters directly to your
strategy constructor. If you want distributed backtests or remote live trading,
define a configuration.

`StrategyConfig` is implemented in Rust. Its `__new__` reads the base fields (`strategy_id`, `order_id_tag`,
`oms_type`, and the rest) out of the constructor call and validates them, ignoring any keyword it does not
recognize. The base class has no `__init__`.

A subclass thus needs only three things:

- Declare its own fields as keyword-only arguments, so no positional argument is matched against a
  base field.
- Accept `**_kwargs` so the base fields pass through the subclass signature.
- Call `super().__init__()` with no arguments, then assign its own fields.

Do not give a custom field the same name as a base field. Both constructors would read it. `__new__` raises a
`TypeError` when the value does not match the base field's type.

Here is an example configuration:

```python
from decimal import Decimal

from nautilus_trader.config import StrategyConfig
from nautilus_trader.model import Bar
from nautilus_trader.model import BarType
from nautilus_trader.model import InstrumentId
from nautilus_trader.model import StrategyId
from nautilus_trader.trading import Strategy


# Configuration definition
class MyStrategyConfig(StrategyConfig):
    def __init__(
        self,
        *,
        instrument_id: InstrumentId,
        bar_type: BarType,
        trade_size: Decimal,
        fast_ema_period: int = 10,
        slow_ema_period: int = 20,
        **_kwargs,
    ) -> None:
        super().__init__()
        self.instrument_id = instrument_id
        self.bar_type = bar_type
        self.trade_size = trade_size
        self.fast_ema_period = fast_ema_period
        self.slow_ema_period = slow_ema_period


# Strategy definition
class MyStrategy(Strategy):
    def __init__(self, config: MyStrategyConfig) -> None:
        # Always initialize the parent Strategy class
        # After this, configuration is stored and available via `self.config`
        super().__init__(config)

        # Custom state variables
        self.time_started = None
        self.count_of_processed_bars: int = 0

    def on_start(self) -> None:
        self.time_started = self.clock.utc_now()  # Remember time, when strategy started
        self.subscribe_bars(
            self.config.bar_type
        )  # See how configuration data are exposed via `self.config`

    def on_bar(self, bar: Bar):
        self.count_of_processed_bars += 1  # Update count of processed bars


# Instantiate configuration with specific values. By setting:
#   - InstrumentId - we parameterize the instrument the strategy will trade.
#   - BarType - we parameterize bar-data, that strategy will trade.
#   - StrategyId - we name this instance, which also fixes its order ID tag.
config = MyStrategyConfig(
    instrument_id=InstrumentId.from_str("ETHUSDT-PERP.BINANCE"),
    bar_type=BarType.from_str("ETHUSDT-PERP.BINANCE-15-MINUTE-LAST-EXTERNAL"),
    trade_size=Decimal("1"),
    strategy_id=StrategyId("MyStrategy-001"),
)

# Pass configuration to our trading strategy.
strategy = MyStrategy(config=config)
```

Read configuration through `self.config`, and keep runtime state in direct strategy attributes:

- Configuration data (accessed through `self.config`):
  - Contains initial settings, that define how the strategy works.
  - Example: `self.config.trade_size`, `self.config.instrument_id`

- Strategy state variables (as direct attributes):
  - Track any custom state of the strategy.
  - Example: `self.time_started`, `self.count_of_processed_bars`

This separates initial settings from changing state, making code easier to understand and maintain.

:::note
A strategy often trades a single instrument, but machine resources are the only limit on how many instruments
it can work with.
:::

### Claiming external orders

Live adapters can report venue orders that a strategy did not submit or that NautilusTrader has not
yet observed locally. NautilusTrader creates these as external orders and assigns them to the
`EXTERNAL` strategy unless an active claim identifies another strategy as their owner.

Set `external_order_instrument_ids` to list the instruments a strategy intends to claim for
external orders, fills, and materialized reconciliation activity:

```python
from nautilus_trader.config import StrategyConfig
from nautilus_trader.model import InstrumentId


config = StrategyConfig(
    external_order_instrument_ids=[
        InstrumentId.from_str("ETHUSDT-PERP.BINANCE"),
    ],
)
```

`external_order_instrument_ids` is serializable configuration intent. When a live node registers the strategy,
the runtime materializes that intent as active external order claims in the shared cache. Each claim assigns
one `InstrumentId` to one `StrategyId`.

Registration fails without changing the active claims if:

- The shared cache is already borrowed.
- The list repeats an instrument.
- Any listed instrument already has a claim, including a claim for the same strategy.

After registration, call `set_external_order_instrument_ids(...)` to replace the strategy's complete active
claim set. The method:

- Keeps listed claims already owned by the strategy.
- Releases omitted claims.
- Acquires listed instruments that have no owner.

Passing an empty list releases each claim owned by the strategy. If an instrument appears more than once or
belongs to another strategy, the call fails and leaves the active claim set unchanged.

A change affects ownership decisions made after the update. It does not reassign external orders already held
in the cache.

The strategy must be registered before it can update active claims, and the update fails if the shared cache
is already borrowed. For Python strategies, this method changes active routing state. The original
`strategy.config` object continues to show the construction intent.

Stopping a strategy keeps its active claims so routing stays stable if it restarts. Removing the strategy from
its trader releases the claims. A cache reset also preserves them.

:::warning
Transferring an instrument between strategies requires two calls: the existing owner releases the
instrument before the new owner claims it. The transfer is not atomic across strategies. An external
report processed between those calls has no active claim and is assigned to the `EXTERNAL` strategy.
:::

See [External order creation](execution/reconciliation.md#external-order-creation) for how execution and
reconciliation use active claims.

### Managed GTD expiry

A strategy can manage expiry for GTD (*Good 'till Date*) orders. Use local management when the exchange or
broker does not support that time in force. You can also use it when you prefer local expiry management.

To use this option, pass `manage_gtd_expiry=True` to your `StrategyConfig`. When you submit an order with a
GTD time in force, the strategy starts an internal time alert. When that alert fires, the strategy cancels the
order if it is not already *closed*.

On start, the strategy also reinstates alerts for its open GTD orders held in the cache, and cancels
any whose expiry has already passed.

When a cancel request is rejected or denied, a running strategy preserves existing alerts. If another
cancel command remains pending, it takes no timer action. For an open or inflight GTD order with a
missing expiry alert:

- After `OrderCancelDenied`, if expiry has passed, it logs a warning and leaves the order open without retrying.
- After `OrderCancelRejected`, if expiry has passed, it immediately retries the cancel.
- If expiry has not passed, it restores the expiry alert.

This runs before `on_order_cancel_rejected` or `on_order_cancel_denied`. An immediate retry can return
the order to `PENDING_CANCEL` before the rejected callback runs. A stopped strategy does not restore
alerts or retry cancels on rejection or denial.

Check how your adapter handles GTD. For example, [Binance](../integrations/binance.md#gtd-policy)
uses native GTD by default on USD-M and rejects native GTD on Spot and COIN-M. For local expiry,
set `manage_gtd_expiry=True` on the strategy and `use_gtd=False` on the Binance execution client.
The adapter omits the venue expiry, so the strategy must send a cancel when the order expires.
If you enable both mechanisms, the strategy can send a cancel before the cache receives the
venue's expiry event.

### Multiple strategies

For multiple instances of the same strategy with different configurations (such as trading different
instruments), give each a **unique strategy ID and order ID tag**.

The system must be able to identify which strategy owns each command and event. The order ID tag also keeps
generated client order IDs unique across strategies for the same trader.

#### Order ID tag

Set `strategy_id` on each config. The runtime takes the order ID tag from the final hyphen-separated part of
the strategy ID. Thus, `MyStrategy-001` and `MyStrategy-002` produce the tags `001` and `002`.

Supplying `order_id_tag` as well appends the tag to the runtime strategy ID, unless the ID already
ends with that tag. For example, `strategy_id=StrategyId("MyStrategy-PRIMARY")` with
`order_id_tag="ABC"` registers as `MyStrategy-PRIMARY-ABC`.

A strategy registered without `strategy_id` takes its base ID from the strategy type name. An `order_id_tag`
becomes the suffix, so `MyStrategy` with `order_id_tag="ABC"` registers as `MyStrategy-ABC`. Without a tag,
registration assigns the next numeric tag, starting with `000`.

Because the runtime reads the tag back from the final hyphen-separated part of the strategy ID, an
`order_id_tag` cannot contain a hyphen. `StrategyConfig(order_id_tag="A-B")` raises a `ValueError`,
and so does a subclass constructed with that keyword. A config class that does not inherit from
`StrategyConfig` carries the tag to registration instead, which raises a `RuntimeError`.

The trader ID carries a tag in the same way, and its final hyphen-separated part reaches the same
generated IDs. See [Configure a live trading node](../how_to/configure_live_trading.md) for the
requirement that it stays unique across nodes.

:::note
The platform has built-in safety measures. A duplicated strategy ID raises a `RuntimeError` that indicates the
strategy ID is already registered. Two different strategy IDs that share an order ID tag raise a
`RuntimeError` that reports the tag conflict.
:::

:::info[Rust implementation]
Rust treats `StrategyConfig` as immutable construction input. The runtime
`StrategyId` carries the order ID tag, matching the Python behavior. This keeps
actor registration, client order ID generation, order list ID generation, and
position ID generation aligned through `strategy_id.get_tag()`.
:::

See the [`StrategyId` API Reference](/docs/python-api-latest/model/identifiers.html) for further details.

## Related guides

- [Actors](actors.md) - Base class that strategies extend.
- [Events](events/) - Event types and handler dispatch.
- [Orders](orders/) - Order types and management from strategies.
- [Backtesting](backtesting/) - Test strategies with historical data.
