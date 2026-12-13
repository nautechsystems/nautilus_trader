# Callback Queueing

During a run, NautilusTrader queues the callbacks of actors, strategies, and execution algorithms and
delivers them at boundary points, in publication order. A **callback** is one call of an `on_*`
handler with one event. This guide explains what a handler can assume about state, when the callbacks
caused by its own calls run, and how a delivery failure ends a run. The [scenarios](#scenarios) show
these rules in backtest and live runs.

A **run** lasts for the duration of one of these calls:

- **Backtest**: `BacktestEngine` `run()` or `end()`.
- **Live**: `LiveNode` `run()`, or the coroutine from `run_async()` while it runs (`run` or
  `run_with_mode` in Rust). A sandbox node uses the same live delivery rules.

Outside a run, [delivery is synchronous](#synchronous-delivery).

## How delivery works

When an engine or component publishes an event, each subscribed component receives a queued callback.
The runtime delivers pending callbacks at the next **boundary point**, where the operation that
published the event has completed.

| Runtime  | Boundary points                                                               | Delivery at each point                                 |
| -------- | ----------------------------------------------------------------------------- | ------------------------------------------------------ |
| Backtest | After each data point, each venue settling pass, and each timer handler       | Every pending callback, before simulated time advances |
| Live     | At the start of each loop turn, with extra passes during order reconciliation | Up to 1,024 callback slots per drain pass              |

Both runtimes follow these rules:

| Rule                | Guarantee                                                                                                                                                                                                      |
| ------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Publication order   | Callbacks run in the order of their publications, across all components and topics                                                                                                                             |
| Component order     | A higher subscription priority runs first. Among components with equal priority, the order is unspecified and can differ between runs                                                                          |
| Cause before effect | If a handler for event A publishes event B, every pending callback for A runs before any callback for B                                                                                                        |
| No nested delivery  | A handler runs to completion before the next callback starts                                                                                                                                                   |
| Running components  | Data, order, and position handlers run only if the component is running when the event arrives and has not changed lifecycle state before delivery. A stop, reset, or resume between the two skips the handler |

:::warning
Quote, trade, and bar subscriptions take no priority argument, so components that subscribe to the
same market data have equal priority. Do not make one of them depend on another having handled the same event
first. That order can change between two runs of a backtest with the same data and configuration,
and so can the order of the commands that their handlers send. When one component must act after
another, have the first publish a signal or data, and do the dependent work in the `on_signal` or
`on_data` handler of the second. `subscribe_signal` takes a `priority`.
:::

## Calls made inside a handler

A call that a handler makes applies its direct effect before it returns. The callbacks that the call
causes run after the handler returns, behind the callbacks already pending.

| Call made in a handler                             | Applied before the call returns                                                                                                                                                                             | Runs after the handler returns                                                                              |
| -------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------- |
| `submit_order`                                     | The cache holds the order as `INITIALIZED`                                                                                                                                                                  | `on_order_initialized` and `on_order_submitted`                                                             |
| `publish_signal`, `publish_data`                   | The publication is queued for each subscriber                                                                                                                                                               | Each subscriber's handler                                                                                   |
| `stop()`                                           | The stop request. Without `manage_stop`, the strategy stops and `on_stop` runs before `stop()` returns. With `manage_stop`, `stop()` starts a market exit and defers the stop while the exit is in progress | With `manage_stop`, `post_market_exit` then `on_stop`, if the stop is still pending when the exit completes |
| The other lifecycle calls, and state save and load | The whole effect. These calls are not queued                                                                                                                                                                | None                                                                                                        |

Position events follow the same rule. `on_order_filled` can read the position that its fill opened.
`on_position_opened` runs after `on_order_filled` returns, if the strategy is still running, and
before the callbacks of anything that handler published.

## State a handler reads

A handler receives the event that triggered it and reads the [cache](cache.md) as it stands when the
handler runs. The event records what happened. The cache records current state. Delivery does not
provide a snapshot of the cache at the time of the event.

| Cache relative to the event | Reason                                                                                                                                                   |
| --------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Never behind                | The engine applies the cache updates of an order or position event before it publishes the event, so the cache includes every update that the event made |
| Possibly ahead              | The engine applies every event of one operation before the boundary point, so the cache can already include later events                                 |

This is deliberate. A handler that read the cache as it stood at an earlier event could act on state
that no longer holds: it finds an order open and tries to cancel it after the order has filled. The
developer guide explains
[why delivery provides no event-time snapshot](../developer_guide/callback_dispatch.md#why-delivery-provides-no-event-time-snapshot).

Read the source that answers the question:

| Question                         | Read                                                 | Example                                       |
| -------------------------------- | ---------------------------------------------------- | --------------------------------------------- |
| What did this event do?          | The event, and the order's event history when needed | `event.last_qty`, `order.events()`            |
| What should the strategy do now? | The cache and portfolio                              | `order.is_closed`, `portfolio.net_position()` |

Do not infer what an event did from cached state. A fill handler can find its order closed by a
later cancel. A handler that tracks a running total must use the quantity from its own fill event.
If it refreshes the total from the cache instead, the handler of each later event must find no
difference left to add. A [price restatement](events/order_filled.md) repeats the `trade_id` of an
earlier fill at a new price and adds no quantity. Scan the order history up to the current event ID
to identify restatements, even if the handler missed the earlier fill.

This example covers fills whose order history remains in the cache until delivery. Synthetic
spread-leg fills can arrive without a cached order. For those fills, count each
`(client_order_id, trade_id)` once. If orders can be purged before delivery, retain the relevant
fill history so the handler can identify restatements before adding quantity.

```python
def on_order_filled(self, event: OrderFilled) -> None:
    order = self.cache.order(event.client_order_id)
    if order is None:
        # This handler tracks fills for cached orders only
        return

    for earlier in order.events():
        if earlier.event_id == event.event_id:
            self.filled += event.last_qty.as_decimal()
            break
        if isinstance(earlier, OrderFilled) and earlier.trade_id == event.trade_id:
            break

    if order.is_closed:
        self.working.discard(event.client_order_id)
```

See [Order accepted and filled in one pass](#order-accepted-and-filled-in-one-pass) and
[Several fills in one pass](#several-fills-in-one-pass) for worked sequences.

## Scenarios

In the backtest scenarios, a strategy subscribes to quotes. The tables show selected hooks in the
order they run, with the state that each reads from the cache. The simulated venue keeps the default
`use_market_order_acks=False`, so it sends no `OrderAccepted` for a market order. A live node follows
the same rules, with [differences](#backtest-and-live-differences) in how far the cache runs ahead.

### Order accepted and filled in one pass

A strategy submits a marketable limit order from `on_quote`. The simulated venue accepts and fills
the order in one settling pass, so both events reach the cache before either handler runs:

| Step                   | Order status in the cache | Open positions |
| ---------------------- | ------------------------- | -------------- |
| `submit_order` returns | `INITIALIZED`             | 0              |
| `on_order_initialized` | `INITIALIZED`             | 0              |
| `on_order_submitted`   | `SUBMITTED`               | 0              |
| `on_order_accepted`    | `FILLED`                  | 1              |
| `on_order_filled`      | `FILLED`                  | 1              |
| `on_position_opened`   | `FILLED`                  | 1              |

`on_order_accepted` never reads `ACCEPTED` in this sequence. The event shows that the venue accepted
the order.

### Several fills in one pass

A strategy submits a market order for 5,000. The simulated venue fills it in two parts in one
settling pass:

| Step                  | Quantity in the event | `order.filled_qty` in the cache | Position quantity in the cache |
| --------------------- | --------------------- | ------------------------------- | ------------------------------ |
| `on_order_filled`     | `last_qty` 2,000      | 5,000                           | 5,000                          |
| `on_position_opened`  | `quantity` 2,000      | 5,000                           | 5,000                          |
| `on_order_filled`     | `last_qty` 3,000      | 5,000                           | 5,000                          |
| `on_position_changed` | `quantity` 5,000      | 5,000                           | 5,000                          |

When the venue emits several fills for one order in one pass, each `on_order_filled` call finds the
order with all of them applied. A handler that adds `order.filled_qty` on each call counts 10,000.
Add `event.last_qty` instead, under the [running-total rule](#state-a-handler-reads). Each position
event carries the position quantity after its own fill.

### Follow-up order from a fill handler

A strategy buys at market (`ENTRY`). Its `on_order_filled` handler submits a sell limit order
(`TARGET`) above the market. A later quote reaches the limit price:

| Step                                | `ENTRY`  | `TARGET`         | Open positions |
| ----------------------------------- | -------- | ---------------- | -------------- |
| `on_order_filled` for `ENTRY`       | `FILLED` | Not in the cache | 1              |
| `submit_order` returns for `TARGET` | `FILLED` | `INITIALIZED`    | 1              |
| `on_position_opened`                | `FILLED` | `INITIALIZED`    | 1              |
| `on_order_initialized` for `TARGET` | `FILLED` | `INITIALIZED`    | 1              |
| `on_order_submitted` for `TARGET`   | `FILLED` | `SUBMITTED`      | 1              |
| `on_order_accepted` for `TARGET`    | `FILLED` | `ACCEPTED`       | 1              |
| `on_order_filled` for `TARGET`      | `FILLED` | `FILLED`         | 0              |
| `on_position_closed`                | `FILLED` | `FILLED`         | 0              |
| `on_quote` for the later quote      | `FILLED` | `FILLED`         | 0              |

- **Pending callbacks first**: `on_position_opened` was pending when the handler submitted `TARGET`,
  so it runs before every `TARGET` callback.
- **One event in a pass**: `TARGET` rests at the venue, so `on_order_accepted` reads `ACCEPTED`.
- **Fill before quote**: In a backtest, the venue receives each quote before the strategy does. It
  matches `TARGET` against the later quote, so the fill and position callbacks run before
  `on_quote`. In a live node, the quote and the fill are independent inputs.

### Signal to another component

A strategy publishes a signal from `on_order_filled`. An actor subscribes to that signal:

| Step                     | Component | Order status in the cache | Open positions |
| ------------------------ | --------- | ------------------------- | -------------- |
| `on_order_filled`        | Strategy  | `FILLED`                  | 1              |
| `publish_signal` returns | Strategy  | `FILLED`                  | 1              |
| `on_position_opened`     | Strategy  | `FILLED`                  | 1              |
| `on_signal`              | Actor     | `FILLED`                  | 1              |

The actor's handler runs after `on_order_filled` returns and after `on_position_opened`, which was
pending before the signal. The actor reads the filled order and the open position.

### Two strategies on one quote

Strategies A and B subscribe to the same quotes. Each submits a market order from `on_quote`. In
this run, A receives the quote first:

| Step                                       | Order of A    | Order of B       |
| ------------------------------------------ | ------------- | ---------------- |
| A: `on_quote`, `submit_order` returns      | `INITIALIZED` | Not in the cache |
| B: `on_quote`, `submit_order` returns      | `INITIALIZED` | `INITIALIZED`    |
| A: `on_order_initialized`                  | `INITIALIZED` | `INITIALIZED`    |
| B: `on_order_initialized`                  | `INITIALIZED` | `INITIALIZED`    |
| A: `on_order_submitted`                    | `SUBMITTED`   | `INITIALIZED`    |
| B: `on_order_submitted`                    | `SUBMITTED`   | `SUBMITTED`      |
| A: `on_order_filled`, `on_position_opened` | `FILLED`      | `FILLED`         |
| B: `on_order_filled`, `on_position_opened` | `FILLED`      | `FILLED`         |

- **Quote handlers first**: The `on_quote` callback of B was pending for the same quote, so it runs
  before any callback for the order of A.
- **Both orders in one pass**: The venue fills both orders in one settling pass, so each fill
  handler finds both orders `FILLED`.
- **Component order**: In another run of the same backtest, B can receive the quote first. In this
  scenario, A and B then swap in every row.

### Strategy stopped inside a handler

A strategy calls `stop()` from `on_order_filled`. The strategy does not set `manage_stop`:

| Step                        | Result                                                                              |
| --------------------------- | ----------------------------------------------------------------------------------- |
| `on_order_filled`           | Order `FILLED`, one open position                                                   |
| `stop()`                    | `on_stop` runs before `stop()` returns. The handler then finds `is_running()` false |
| `on_position_opened`        | Skipped. It was pending when the strategy stopped                                   |
| `on_quote` for later quotes | Not called                                                                          |

The position stays open in the cache, and `on_stop` can read it.

### Order filled during a live run

A strategy submits a market order from `on_quote` to open a position. When the venue reports the fill,
the node updates the order and opens the position before it delivers `on_order_filled`. The strategy
can read the position from that handler. If the strategy remains eligible, `on_position_opened`
follows `on_order_filled` and runs before any callbacks produced by the fill handler.

## Synchronous delivery

These paths call the handler before the publishing call returns:

| Path                                                            | Synchronous delivery                                                                                                                                           |
| --------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Outside a run                                                   | Before a run starts, after it returns, and between the batches of a streaming backtest. Also a Rust `LiveNode` driven by `start` and `stop`, without `run`     |
| [Python topic messaging](message_bus.md#python-topic-messaging) | A callable registered with `subscribe_topic` runs before `publish_message` returns, also during a run                                                          |
| Timer callbacks                                                 | A `callback` passed to `set_timer` or `set_time_alert` runs when the node handles the timer. In a live node it can run before callbacks that are still pending |

A timer with no callback delivers to `on_time_event` through the queue.

## Limits and failures

Each backtest engine or live node thread has one queue with fixed limits. They are safety limits,
not sizing guidance, and have no configuration:

| Limit                                  | Value     | Workload that reaches it                                                                                        |
| -------------------------------------- | --------- | --------------------------------------------------------------------------------------------------------------- |
| Pending callbacks                      | 65,536    | One handler or engine operation that queues more before it returns, or live fan-out above 1,024 under a backlog |
| Measured storage of pending events     | 128 MiB   | Pending callbacks that hold large payloads                                                                      |
| Callbacks caused by one original event | 1,048,576 | Components that publish in response to each other without end                                                   |

Each publication counts once for each subscriber. While a callback from the queue runs, its slot
still counts toward the pending limit. With all other slots free, it can queue at most 65,535 more.

A live node processes up to 1,024 callback slots at the start of each steady-state loop turn. It
then handles at most one ready channel message. When no message is ready, it can continue draining
on later turns.

The drain keeps pace when each message and the callbacks it causes add at most 1,024 slots in total
and other work adds none. A sustained stream that adds more slots per message can fill the queue.
One example is a quote stream with more than 1,024 subscribed components.

A limit failure is fatal for the run:

- The call that exceeds the limit does not raise. The runtime reports the failure at the next
  boundary point.
- No further callback runs. Effects that already completed are not rolled back.
- The run call returns the error. Python raises `RuntimeError` with the message
  `Callback storage limit exceeded` or `Callback chain delivery limit exceeded`.

Each runtime then stops its strategies without a market exit:

| After the failure | Backtest                                                       | Live                                                                                             |
| ----------------- | -------------------------------------------------------------- | ------------------------------------------------------------------------------------------------ |
| Runtime           | The engine ends the run                                        | The node shuts down and disconnects its clients                                                  |
| Strategies        | Each active strategy stops at once                             | Each strategy stops at once, including one configured with `manage_stop`                         |
| Hooks             | `on_stop` runs. `on_market_exit` and `post_market_exit` do not | `on_stop` runs. No market exit runs, and the node does not process commands that `on_stop` sends |
| Exposure          | Simulated positions stay in the cache for inspection           | Orders and positions can remain open at the venue                                                |

A failure during live startup stops the node before the trader starts.

:::warning
After a fatal callback failure, a live node stops without a market exit and discards commands sent
from `on_stop`. Check the venue for open orders and positions and manage that exposure before you
restart. [Dispose of the failed node on its owning thread](live.md#hosted-event-loops).
:::

For other failure messages, including `RuntimeError` messages that begin with `Cannot read` or
`Cannot modify`, see the
[dispatch diagnostics](../developer_guide/callback_dispatch.md#reentrancy-and-dispatch-diagnostics).

## Backtest and live differences

The delivery rules are the same in both runtimes. The boundary points differ:

| Aspect                   | Backtest                                                                                                                          | Live                                                         |
| ------------------------ | --------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------ |
| Pending callbacks        | All delivered before simulated time advances                                                                                      | Up to 1,024 slots per drain pass. A backlog delays delivery  |
| Cache ahead of the event | When the venue emits several events in one pass                                                                                   | When one operation applies several events, or callbacks wait |
| Sequence                 | Publication order, driven by the replayed data. [Component order](#how-delivery-works) can change later publications between runs | Publication order. Independent inputs can interleave         |

A live node applies several events in one operation when a venue report carries an order with its
fills and when a batch cancel arrives.

A backtest therefore shows intermediate order states in the cache less often than a live venue. In
the [first scenario](#order-accepted-and-filled-in-one-pass), the backtest handler finds the order
`FILLED`. A live handler for the same order can find it `ACCEPTED`, because a live venue usually
sends each event in its own message. Do not make logic depend on a handler that reads an
intermediate status, such as `ACCEPTED` or `PARTIALLY_FILLED`, from the cache.

## Related guides

- [Strategies](strategies.md): Strategy handlers and trading commands.
- [Actors](actors.md): Data handlers, timers, and lifecycle.
- [Events](events/): Event types and handler order.
- [Message Bus](message_bus.md): Publication styles and Python topic messaging.
- [Backtest execution flow](backtesting/execution-flow.md): The backtest main loop and venue settling.
- [Live Trading](live.md): Live node lifecycle and dispatch priority.
- [Callback Dispatch Contract](../developer_guide/callback_dispatch.md): The implementation contract
  for maintainers.
