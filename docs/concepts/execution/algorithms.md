# Execution Algorithms

An `ExecutionAlgorithm` receives primary orders selected by `exec_algorithm_id` and can split them
into smaller spawned orders. Use this page to configure the native Rust TWAP and SPLIT
algorithms, write a custom algorithm, and manage spawned orders.

For the component and routing model, see [Execution](index.md#execution-flow).

## Lifecycle

The trader starts actors, execution algorithms, then strategies. Strategies can submit orders to
algorithms from `on_start`. During normal shutdown, algorithms stay available through the last
strategy's `on_stop`, including when a managed market exit delays that callback. The trader then
stops algorithms and finally actors.

### Live restarts

After a live process restart, [startup reconciliation](reconciliation_startup.md) can recover orders and
fills from venue reports. It cannot reconstruct unsent slices or timers. SPLIT does not resubmit
remaining slices, and TWAP does not resume its schedule.

To request cancellation of the orders that still work at the venue, set
`StrategyConfig.cancel_algo_orders_on_start` to `true` (default `false`). On each start, before the
`on_start` hook runs, the strategy selects its own orders that have an `exec_algorithm_id`.

- **Prerequisites**: Register the strategy with its original `strategy_id` and restore the same
  persistent cache. Orders recreated from venue reports alone lack `exec_algorithm_id`, so the
  strategy does not select them. Keep startup reconciliation enabled to refresh the cached states
  first. If a client returns no mass status, startup continues with the cached states.
- **Selected states**: `ACCEPTED`, `TRIGGERED`, `PENDING_UPDATE`, and `PARTIALLY_FILLED`.
- **In-flight orders**: The strategy skips `SUBMITTED` and `PENDING_CANCEL` orders. Check them against
  the venue. A restored `PENDING_CANCEL` order can still be working, and `cancel_order` does not send
  another request for it. Cancel it directly at the venue.
- **Local orders**: The strategy skips `INITIALIZED`, `EMULATED`, and `RELEASED` orders. The
  `OrderEmulator` reloads cached emulated orders at startup and can still release them to the algorithm.
- **Request only**: Startup does not wait for the venue to confirm cancellation. Orders can still
  fill, and the venue can reject a request. If the strategy cannot send a request, it logs an error and
  continues with the remaining orders. The option does not close positions.
- **Running algorithms**: The option does not stop an algorithm. If the algorithm still runs when the
  strategy starts, it can submit more orders, including the canceled quantity.

:::warning[Check the venue after a failed start]
If trader startup fails after the strategy requests cancellation, the node disconnects its clients before
it handles the requests. The orders can stay open at the venue while the cache holds them as
`PENDING_CANCEL`, so the next start skips them.
:::

If the strategy must not overlap the prior orders, hold its new submissions until the venue confirms
that those orders are closed. The strategy receives venue outcomes through its order event handlers. If
the in-flight check times out, the strategy receives `OrderCancelRejected` by default. The order returns
to its previous status, and the strategy must request cancellation again. Under `ResolveLocally`, the
timeout [closes the order locally](policies.md#terminal-reconciliation-provenance) without venue
confirmation.

### Inactive algorithms

A registered algorithm that isn't running skips its execution hooks and reports denials as follows.

- **Submit** emits `OrderDenied` if the order is absent from the cache or has status `INITIALIZED`
  or `RELEASED`. The same rule applies to each order in a list.
- **Modify** emits `OrderModifyDenied`.
- **Cancel** emits `OrderCancelDenied` and leaves the order uncanceled.

## TWAP (time-weighted average price)

TWAP spreads a primary order across regular intervals to reduce the market impact of submitting
the full quantity at once. To register the native algorithm with an initialized
`BacktestEngine` or `LiveNode`:

```python
from nautilus_trader.model import ExecAlgorithmId
from nautilus_trader.config import ExecutionAlgorithmConfig
from nautilus_trader.trading import TwapAlgorithm

config = ExecutionAlgorithmConfig(exec_algorithm_id=ExecAlgorithmId("TWAP"))
engine.add_exec_algorithm(TwapAlgorithm(config))
```

On `BacktestNode`, pass the run config ID first: `node.add_exec_algorithm(run_config_id, algorithm)`.

Orders routed to TWAP require these string-valued `exec_algorithm_params`:

| Key             | Meaning                                                 |
| --------------- | ------------------------------------------------------- |
| `horizon_secs`  | Horizon used with the interval to determine the slices. |
| `interval_secs` | Time between slices.                                    |

Both values must parse as positive numbers, and `horizon_secs` must be at least `interval_secs`.
The algorithm submits the first slice immediately and the remaining slices at the configured interval.

TWAP divides the order quantity across `floor(horizon_secs / interval_secs)` slices and rounds each
slice down to the instrument size increment:

- **Remainder**: TWAP submits any remainder as an extra final slice. A remainder below the
  instrument minimum quantity joins the last regular slice instead.
- **Whole order**: When a slice would be smaller than the size increment or the minimum quantity,
  TWAP submits the whole order at once.

TWAP denies the primary order before submission when the order type, instrument, or schedule is
unsupported or invalid. When TWAP slices the order, it also denies the order in these cases:

- **Quantity**: The order quantity has more decimal places than the instrument size precision or
  is off the size grid.
- **Slice size**: A slice exceeds the instrument maximum quantity.
- **Schedule capacity**: The interval count is too large to schedule.

For quote-quantity orders, TWAP rounds each slice to the decimal places of the size increment
instead of down to the increment. It skips the remainder merge and the size grid and maximum
quantity denials, because those instrument limits apply to base quantities.

### Shutdown

If a primary order still has unsent slices and hasn't closed when the trader shuts down, native TWAP
reports a shutdown error with the primary order ID and remaining quantity. Shutdown doesn't accelerate
the schedule or wait for venue fills.

## SPLIT (quantity-capped order splitting)

SPLIT submits standalone `MARKET` and `LIMIT` orders in quantity-capped slices through the
normal risk and execution routes. By default, it submits all slices immediately. The original
order is always the final slice. An order that fits submits unchanged unless its quantity needs
more decimal places to represent its exact value. The strategy uses the instrument's size precision
for such a quantity before caching and publishing the initial order. If SPLIT receives a cached
order that still needs this correction, it publishes an `OrderUpdated` event before submission.

SPLIT uses the instrument's `max_quantity` by default. Set the string-valued
`exec_algorithm_params["max_child_qty"]` to a positive quantity in instrument units to lower that
cap or supply a cap when the instrument has no maximum. Each slice must fit the effective cap
and satisfy the instrument's size precision, increment, and minimum quantity. For orders that
need multiple slices, SPLIT also applies the instrument's notional bounds at the limit price or the
available market reference price. Reduce-only orders are exempt from the minimum notional. When SPLIT
divides a Derive limit order that can rest, it uses the venue's resting minimum quantity.

SPLIT redistributes a remainder below the applicable minimum across slices when a legal split
exists. If these limits leave no legal split, SPLIT denies the order before submitting any slice.

SPLIT limits each order to 4,096 slices, including the primary, to bound the number of callbacks
queued during dispatch. If an order requires more slices, SPLIT denies it before submitting any slice.

To register SPLIT from Python under its default `SPLIT` ID:

```python
from nautilus_trader.config import ExecutionAlgorithmConfig
from nautilus_trader.trading import SplitAlgorithm

engine.add_exec_algorithm(SplitAlgorithm(ExecutionAlgorithmConfig()))
```

In Rust, register SPLIT on an initialized `BacktestEngine` or `LiveNode`. Set the same algorithm ID
when creating the order in your registered strategy. With an effective cap of 1,000, this order
produces two 1,000-unit spawned orders and a 500-unit primary:

```rust
use nautilus_model::{enums::OrderSide, identifiers::ExecAlgorithmId, types::Quantity};
use nautilus_trading::{SplitAlgorithm, SplitAlgorithmConfig, Strategy};

let split_id = ExecAlgorithmId::new("SPLIT");
engine.add_exec_algorithm(SplitAlgorithm::new(SplitAlgorithmConfig {
    exec_algorithm_id: Some(split_id),
    ..Default::default()
}))?;

let order = order_factory
    .market()
    .instrument_id(instrument_id)
    .order_side(OrderSide::Buy)
    .quantity(Quantity::from("2500"))
    .exec_algorithm_id(split_id)
    .exec_algorithm_params([("max_child_qty".into(), "1000".into())].into())
    .call();
strategy.submit_order_with(order).call()?;
```

SPLIT denies invalid slice quantities before dispatch. It rejects quote-denominated orders, contingent
orders, and order lists. A fill-or-kill order must fit in one slice. A limit order's display
quantity must fit every slice. Route native stops directly by omitting the algorithm ID. An
emulated stop can use SPLIT after the emulator releases it as a market or limit order.

The primary keeps its client order ID. Use `orders_for_exec_spawn(primary_id)` to track the
group. Each order can be modified, canceled, or filled independently, so a filled primary can
still have open spawned orders. With `manage_gtd_expiry` enabled, the strategy manages each
GTD slice's expiry independently. By default, if a child failure restores quantity to a local primary
during dispatch, SPLIT denies the remainder. Children already handed off follow their usual lifecycle.

### Pacing and retries

Set these string values in the order's `exec_algorithm_params` in Rust or Python. You can enable
pacing and retries independently. SPLIT uses the framework clock in backtests and live trading.

| Key                      | Meaning                                                                         |
| ------------------------ | ------------------------------------------------------------------------------- |
| `min_interval_secs`      | Minimum time between dispatches to risk for this primary, including retries.    |
| `max_retries`            | Additional attempts per spawned child. Omit or set to `"0"` to disable retries. |
| `retry_delay_secs`       | Minimum wait after each eligible denial. The pacing interval also applies.      |
| `retry_max_elapsed_secs` | Shared time limit from the first eligible denial for this primary.              |

SPLIT sends the first slice immediately. Each interval starts when SPLIT dispatches a slice to
the risk engine. The retry count resets for each new slice. The deadline stays the same.

Use positive durations in seconds. A positive `max_retries` requires both retry durations.
Omit both when retries are disabled.

The following Python example enables both options for a single order.

```python
exec_algorithm_params = {
    "max_child_qty": "1000",
    "min_interval_secs": "0.5",
    "max_retries": "2",
    "retry_delay_secs": "1",
    "retry_max_elapsed_secs": "5",
}
```

With retries enabled, SPLIT waits for `OrderSubmitted`, `OrderAccepted`, or `OrderFilled` before
advancing to the next slice. It retries only when the local submit throttler denies that child's
command with `RATE_LIMIT_EXCEEDED`. Each retry uses a fresh client order ID and goes through risk
checks again. SPLIT never retries a venue rejection or the original primary, even for a single slice.

### Denials and unfinished orders

- Your strategy receives an `OrderDenied` with the original reason for **each denied child attempt**.
- On **retry exhaustion**, SPLIT denies the local primary with `RATE_LIMIT_RETRY_EXHAUSTED` if the retry
  count or deadline prevents another retry. A scheduled retry that reaches the deadline triggers
  this event without another child denial.
- The deadline limits when a retry can start. For an **in-flight attempt**, SPLIT waits for the
  outcome even past the deadline. An unknown outcome never triggers another submission.
- If a **working sibling** returns quantity to the primary, SPLIT denies the changed
  remainder at the next dispatch check. With pacing or retries enabled, SPLIT also denies the
  remainder if a child is canceled or expires, or if its pending, confirmed, or filled quantity
  exceeds its allocation. If the venue voids a fill without reopening that quantity, SPLIT denies
  the local remainder and excludes any quantity that still works at the venue.
- Keep child orders in the **cache** until SPLIT finishes. If SPLIT detects that a purge prevents
  it from verifying an outcome or allocation, it denies the local remainder without retrying.
  Purging a child before the risk engine reads its queued command can leave SPLIT waiting for
  an outcome until you cancel the primary or stop the algorithm.
- **Canceling the primary** stops future slices. By the time SPLIT publishes a child's
  `OrderInitialized`, it has committed that child to submission. Cancel the child separately.
- SPLIT reports unfinished schedules during **trader shutdown**. Stopping, degrading, or
  faulting the algorithm cancels its timers and denies scheduled primaries that are still local.

After retry exhaustion, read the primary's quantity from the cache for the unsent remainder.
It already includes the denied slice. Check working children separately before submitting more orders.

In Rust, include `RateLimitRetryExhausted` in exhaustive matches on `OrderDeniedReason` and `OrderDeniedCode`.

## Custom execution algorithms

Rust algorithms can implement `ExecutionAlgorithm::check_shutdown` to report unfinished work.
The default implementation returns success.

To define a Python execution algorithm, subclass `ExecutionAlgorithm` and implement
`on_order(...)`:

```python
from nautilus_trader.model import ExecAlgorithmId
from nautilus_trader.trading import ExecutionAlgorithm
from nautilus_trader.config import ExecutionAlgorithmConfig


class MyExecutionAlgorithm(ExecutionAlgorithm):
    def __init__(self) -> None:
        super().__init__(
            ExecutionAlgorithmConfig(exec_algorithm_id=ExecAlgorithmId("MY-ALGO")),
        )

    def on_order(self, order) -> None: ...
```

Python execution algorithms provide cache and portfolio access, a clock for timers, signals, and
methods for spawning orders.

After registration, the message bus routes an order to the algorithm whose `ExecAlgorithmId` matches the
order's `exec_algorithm_id`. The optional `exec_algorithm_params` field is a `Mapping[str, str]`. Override
`on_order_list(...)` to handle a list as a unit. Its default implementation passes each order to
`on_order(...)`.

Validate required `exec_algorithm_params` keys and parse their string values before executing an
order. Call `deny_order(...)` with a standardized
[reason code](index.md#order-denied-reasons), such as
`VALIDATION_FAILED: horizon_secs not found in exec_algorithm_params`, when the order cannot be
executed.

An order received by an execution algorithm is the **primary order**. Use these methods to create
**spawned orders**:

- `spawn_market(...)`: Creates a `MARKET` order.
- `spawn_market_to_limit(...)`: Creates a `MARKET_TO_LIMIT` order.
- `spawn_limit(...)`: Creates a `LIMIT` order.

Each method takes the primary order as its first argument. By default, the method reduces the
primary order quantity by the spawned `quantity`. Pass `reduce_primary=False` to keep the primary
quantity unchanged.

:::warning
When `reduce_primary=True`, the spawned quantity must not exceed the primary order's `leaves_qty`
(remaining unfilled quantity).
:::

While the primary stays local, spawned-order outcomes affect its quantity as follows:

- **Unfilled quantity**: a spawned order can be denied, rejected, canceled, expired, or refused before
  submission. In these cases, its unfilled proportion is restored in the primary order's quantity units. This
  also applies when a venue converts a quote-quantity spawn to base quantity.
- **Late fill**: a late fill on a canceled spawn re-deducts the corresponding restored quantity while the
  primary stays locally mutable. If that quantity was already reused by a later spawn, the excess is netted
  from that spawn's own restoration instead.

Once primary submission is handed off, its quantity is committed and is not changed by a later
spawn outcome.

Converted quote-quantity spawns calculate the remaining unfilled quantity from cumulative fills and
round it down to the primary's quantity precision. The total deduction does not depend on how many
fill events report the filled quantity.

If a [fill is voided](../events/order_fill_voided.md) after any spawn's unfilled quantity was restored, the
correction returns the additional unfilled quantity while the primary stays local. It first offsets any
late-fill quantity that could not be deducted from the primary.

An execution algorithm can keep spawning orders, submit the remaining primary order, or do both.
The built-in TWAP algorithm submits the remaining primary order on the final interval.

## Spawned orders

Each spawned order sets `exec_spawn_id` to the primary order's `client_order_id`.

When hyphens are enabled (`use_hyphens_in_client_order_ids=True`), its own `client_order_id`
follows this pattern:

```text
{exec_spawn_id}-E{spawn_sequence}
```

For example, the first order spawned from `O-20230404-001-000` has the ID
`O-20230404-001-000-E1`.

When hyphens are disabled (`use_hyphens_in_client_order_ids=False`), the algorithm derives a
32-character UUID from the full primary order ID and the spawn sequence. The same inputs produce
the same child ID. The UUID contains only hexadecimal characters, which meets OKX's client order
ID requirements. For venues with tight ID length limits, set
`use_hyphens_in_client_order_ids: Some(false)` in the Rust algorithm config to avoid
appending a suffix to a long primary ID.

When the setting is omitted or `None`, the algorithm uses hyphens if the primary order ID contains
one.

:::note
The primary and spawned terminology distinguishes execution slicing from parent and child
contingent-order relationships.
:::

## Execution algorithm order queries

The `Cache` provides two primary queries:

- `orders_for_exec_algorithm(...)`: Returns orders for an algorithm, with optional venue,
  instrument, strategy, account, and side filters.
- `orders_for_exec_spawn(...)`: Returns the primary order and its spawned orders for a primary
  `ClientOrderId`.

## Related guides

- [Execution](index.md): Component routing, OMS behavior, risk checks, and command outcomes.
- [Execution policies](policies.md): Order-state and command-delivery boundaries.
- [Orders](../orders/): Order types, instructions, and state transitions.
