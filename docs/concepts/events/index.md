# Events

NautilusTrader uses events to report changes to orders, positions, accounts, and system state.
Clocks also deliver events for timers and alerts. This guide covers event dispatch and how order
fills and corrections produce position events.

## Event categories

| Category | Examples                                        | Origin                          |
| -------- | ----------------------------------------------- | ------------------------------- |
| Order    | `OrderAccepted`, `OrderFilled`, `OrderCanceled` | Execution pipeline              |
| Position | `PositionOpened`, `PositionAdjusted`            | Fills and accounting changes    |
| Account  | `AccountState`                                  | `ExecutionClient` / `Portfolio` |
| System   | `ComponentStateChanged`, `QueueStateChanged`    | Components and the live node    |
| Time     | `TimeEvent`                                     | `Clock` (timers and alerts)     |

## Handler dispatch

When an order or position lifecycle event reaches a strategy, the **specific handler** runs
before the **aggregate handler**. You can implement either handler or both.

A strategy must be running when it starts handling an order or position event. It skips events that
arrive before start or after stop.

During queued delivery, Python checks again before the aggregate handler. If the specific handler
stops the strategy, Python skips the aggregate handler for that event, even if the strategy resumes.
Native Rust strategies call both handlers in the same callback, so the aggregate handler still runs
if the specific handler stops the strategy.

During a backtest or live run, a handler runs after the engine operation that published its event
completes, so the cache can already include later events: `on_order_accepted` can find its order
`FILLED`. See [Callback Queueing](../callback_queueing.md#state-a-handler-reads).

Python data actors do not expose order event callbacks or the raw message bus. Use signals to send
derived values from a strategy to a data actor. See
[Actors: order event handling](../actors.md#order-event-handling).

### Order events

1. Specific handler (for example, `on_order_filled`).
1. `on_order_event` (aggregate handler).

### Position events

For the position lifecycle events dispatched to strategies:

1. Specific handler (for example, `on_position_opened`).
1. `on_position_event` (aggregate handler).

### System events

Actors, strategies, and execution algorithms can subscribe to system events on the in-process
message bus. Each subscription has its own handler.

| Event                   | Subscription                  | Handler              |
| ----------------------- | ----------------------------- | -------------------- |
| `ComponentStateChanged` | `subscribe_component_state()` | `on_component_state` |
| `QueueStateChanged`     | `subscribe_queue_state()`     | `on_queue_state`     |
| `SocketStateChanged`    | `subscribe_socket_state()`    | `on_socket_state`    |

Use [component lifecycle events](../actors.md#component-lifecycle-state) to observe state transitions
in backtests and live runs. The live node also reports
[queue pressure](../actors.md#queue-pressure-state). Adapters that report transport changes let you
monitor [socket availability](../actors.md#socket-transport-state).
A connected socket alone does not establish that the adapter has authenticated or restored subscriptions.

### Time events

Timers and alerts produce `TimeEvent` objects. Pass a `callback` when calling `set_timer` or
`set_time_alert` to direct events to your own method.

If you omit the callback:

- A callback previously registered under the same name is used when present.
- Otherwise, the strategy's default handler calls `on_time_event` only if the strategy is running
  when delivery begins.

## Order events

Order events initialize an order, change its state, or correct its fill history. The execution pipeline
applies them to the order and cache, then publishes them on the `MessageBus`. The table below shows the
primary transitions. Partially filled, external, and triggered orders support additional transitions
documented in the full [order state flow](../orders/index.md#order-state-flow).

| Event                                             | Primary transition                                     | Handler                    |
| ------------------------------------------------- | ------------------------------------------------------ | -------------------------- |
| [`OrderInitialized`](order_initialized.md)        | Create or materialize order                            | `on_order_initialized`     |
| [`OrderDenied`](order_denied.md)                  | Initialized -> Denied                                  | `on_order_denied`          |
| [`OrderEmulated`](order_emulated.md)              | Initialized -> Emulated                                | `on_order_emulated`        |
| [`OrderReleased`](order_released.md)              | Emulated -> Released                                   | `on_order_released`        |
| [`OrderSubmitted`](order_submitted.md)            | Initialized/Released -> Submitted                      | `on_order_submitted`       |
| [`OrderAccepted`](order_accepted.md)              | Submitted -> Accepted                                  | `on_order_accepted`        |
| [`OrderRejected`](order_rejected.md)              | Submitted -> Rejected                                  | `on_order_rejected`        |
| [`OrderTriggered`](order_triggered.md)            | Accepted -> Triggered                                  | `on_order_triggered`       |
| [`OrderPendingUpdate`](order_pending_update.md)   | Accepted -> PendingUpdate                              | `on_order_pending_update`  |
| [`OrderPendingCancel`](order_pending_cancel.md)   | Accepted -> PendingCancel                              | `on_order_pending_cancel`  |
| [`OrderUpdated`](order_updated.md)                | PendingUpdate -> previous status                       | `on_order_updated`         |
| [`OrderModifyDenied`](order_modify_denied.md)     | Preserve order; resolve matching pending update        | `on_order_modify_denied`   |
| [`OrderModifyRejected`](order_modify_rejected.md) | PendingUpdate -> previous status                       | `on_order_modify_rejected` |
| [`OrderCancelDenied`](order_cancel_denied.md)     | Preserve order; resolve matching pending cancellation  | `on_order_cancel_denied`   |
| [`OrderCancelRejected`](order_cancel_rejected.md) | PendingCancel -> previous status                       | `on_order_cancel_rejected` |
| [`OrderCanceled`](order_canceled.md)              | PendingCancel/Accepted -> Canceled                     | `on_order_canceled`        |
| [`OrderExpired`](order_expired.md)                | Accepted -> Expired                                    | `on_order_expired`         |
| [`OrderFilled`](order_filled.md)                  | Accepted -> Filled/PartiallyFilled                     | `on_order_filled`          |
| [`OrderFillVoided`](order_fill_voided.md)         | Correct known fill or assert terminal for unknown fill | `on_order_fill_voided`     |

### Command refusals

- **Denied**: A local refusal produces `OrderModifyDenied` or `OrderCancelDenied` only when the command
  is proven not sent.
- **Rejected**: Venue or simulated matching engine refusals of sent commands produce
  `OrderModifyRejected` or `OrderCancelRejected`. A definitive cancel-replace failure also produces
  `OrderModifyRejected` once a leg is sent, even if a later local check prevents replacement.
- **Ambiguous transport failure**: Neither outcome is proven. The order awaits venue reports and reconciliation.

#### Order state

Denials **do not terminate the order or change its terms**.

- **Command matching**: A denial resolves only a pending command of the same kind with a matching
  `causation_id`. Missing or unmatched IDs leave pending commands unchanged.
- **Status restoration**: With no pending command left, the order returns to its prior working status
  without undoing later fills, amendments, or terminal states.
- **Rejections**: Status restoration requires an exact pending-command match when `causation_id` is
  present; otherwise, it retains legacy behavior.

The pipeline does not create a pending event solely to report a refusal.

#### Callback migration

For strategies and execution algorithms:

- Move local-refusal handling from rejected callbacks to `on_order_modify_denied` and `on_order_cancel_denied`.
- Keep venue-confirmed refusal handling in the rejected callbacks.

A denial emits no companion rejection. Both event families reach `on_order_event`.

**Arrow compatibility**: Older batches without a `causation_id` column decode with `causation_id=None`.

### Common Python order event fields

Each concrete Python order event exposes these fields:

| Field             | Description                                                        |
| ----------------- | ------------------------------------------------------------------ |
| `trader_id`       | Trader instance identifier.                                        |
| `strategy_id`     | Strategy associated with the order.                                |
| `instrument_id`   | Instrument for the order.                                          |
| `client_order_id` | Client-assigned order identifier.                                  |
| `event_id`        | Unique event identifier.                                           |
| `ts_event`        | UNIX timestamp (nanoseconds) when the event occurred.              |
| `ts_init`         | UNIX timestamp (nanoseconds) when the event was initialized.       |
| `causation_id`    | Source command, event, or report that caused this event, if known. |

Each order event page lists its type-specific fields. These include `venue_order_id`, `account_id`,
and `reconciliation` only on the Python event classes that expose them. For example,
[`OrderFilled`](order_filled.md) adds `last_qty`, `last_px`, `trade_id`, and `commission`.
[`OrderFillVoided`](order_fill_voided.md) identifies the corrected trade and carries its cumulative
voided quantity.

## Position events

When the `ExecutionEngine` applies an `OrderFilled` to a position, it creates or updates the cached
position and emits the corresponding lifecycle event. In live trading,
[settlement at contract expiration](../positions.md#settlement-at-contract-expiration) can also
close a position without a closing order or fill.

When an `OrderFillVoided` corrects a locally applied fill, it rebuilds each affected cached position from its
effective fill history. It does not emit an opposite fill. After publishing the correction, the engine emits
`PositionChanged` for a corrected position that stays open or `PositionClosed` for one that is closed. An
order-only correction does not produce a position event.

| Event                                    | When it fires                                               | Handler               |
| ---------------------------------------- | ----------------------------------------------------------- | --------------------- |
| [`PositionOpened`](position_opened.md)   | A fill creates a new position.                              | `on_position_opened`  |
| [`PositionChanged`](position_changed.md) | A fill or correction changes an open position.              | `on_position_changed` |
| [`PositionClosed`](position_closed.md)   | A fill, correction, or settlement leaves the position flat. | `on_position_closed`  |

:::warning[PositionAdjusted never reaches a position handler]
[`PositionAdjusted`](../positions.md#position-adjustments) records quantity or realized PnL changes
outside normal fills, such as base-currency commissions and funding. The `ExecutionEngine` publishes
it, but neither `on_position_event` nor any specific handler receives it. Inspect
`position.adjustments()` for the recorded history.
:::

### From fill to position: the causal chain

The following diagram shows how a single `OrderFilled` event produces a position event, the link
between order management and position tracking.

```mermaid
sequenceDiagram
    participant Venue as Venue
    participant EE as ExecutionEngine
    participant Cache as Cache
    participant Strategy as Strategy

    Venue-->>EE: OrderFilled
    EE->>EE: apply fill to order
    EE->>Cache: update order state
    EE->>EE: determine position ID

    alt No existing position
        EE->>Cache: add new Position
        EE->>Strategy: PositionOpened
    else Position open, not closed by fill
        EE->>Cache: update Position
        EE->>Strategy: PositionChanged
    else Fill closes the position
        EE->>Cache: update Position
        EE->>Strategy: PositionClosed
    end
```

Step by step:

1. **Fill arrival**: the `ExecutionEngine` receives an `OrderFilled` event through the execution
   pipeline.
1. **Order state**: the engine applies the fill to the order object and writes the updated
   order to the `Cache`.
1. **Position ID**: the engine determines which position this fill belongs to, based on OMS
   type and strategy configuration.
1. **Position lifecycle**: the engine creates or updates the position in one of three ways:
   - **No position exists** for this ID: the engine creates a `Position` from the fill, adds it to
     the `Cache`, and emits `PositionOpened`.
   - **Position exists and stays open** after the fill: the engine applies the fill to the position, updates
     the `Cache`, and emits `PositionChanged`.
   - **Position exists and closes** (quantity reaches zero): the engine applies the fill, updates
     the `Cache`, and emits `PositionClosed`.
1. **Position flip**: when a fill reverses the position (for example, a sell of 15 against a long 10), the
   engine splits the fill into two parts. One closes the original position (`PositionClosed`). The other opens
   the new position (`PositionOpened`).

### Position event fields

The three position lifecycle event classes share a core field set and expose additional fields as the position
develops. A check mark means the Python class exposes the field. A dash means the field is absent from that
class.

| Field              | Opened | Changed | Closed | Description                                  |
| ------------------ | ------ | ------- | ------ | -------------------------------------------- |
| `trader_id`        | ✓      | ✓       | ✓      | Trader instance identifier.                  |
| `strategy_id`      | ✓      | ✓       | ✓      | Strategy that owns the position.             |
| `instrument_id`    | ✓      | ✓       | ✓      | Instrument for the position.                 |
| `position_id`      | ✓      | ✓       | ✓      | Unique position identifier.                  |
| `account_id`       | ✓      | ✓       | ✓      | Account the position belongs to.             |
| `opening_order_id` | ✓      | ✓       | ✓      | Order that opened the position.              |
| `closing_order_id` | -      | -       | ✓      | Order that closed the position.              |
| `entry`            | ✓      | ✓       | ✓      | Side of the opening fill.                    |
| `side`             | ✓      | ✓       | ✓      | Current position side.                       |
| `signed_qty`       | ✓      | ✓       | ✓      | Signed quantity (negative=short).            |
| `quantity`         | ✓      | ✓       | ✓      | Unsigned position quantity.                  |
| `peak_quantity`    | -      | ✓       | ✓      | Largest quantity held.                       |
| `last_qty`         | ✓      | ✓       | ✓      | Fill, correction, or settlement quantity.    |
| `last_px`          | ✓      | ✓       | ✓      | Fill, correction, or settlement price.       |
| `currency`         | ✓      | ✓       | ✓      | Position quote currency.                     |
| `avg_px_open`      | ✓      | ✓       | ✓      | Average entry price.                         |
| `avg_px_close`     | -      | ✓       | ✓      | Average exit price, if available.            |
| `realized_return`  | -      | ✓       | ✓      | Realized return as a ratio.                  |
| `realized_pnl`     | ✓      | ✓       | ✓      | Current-cycle realized PnL in cost currency. |
| `unrealized_pnl`   | -      | ✓       | ✓      | Unrealized PnL at `last_px`; zero on close.  |
| `duration`         | -      | -       | ✓      | Time held in nanoseconds.                    |
| `ts_opened`        | -      | ✓       | ✓      | Timestamp when position opened.              |
| `ts_closed`        | -      | -       | ✓      | Timestamp when position closed.              |
| `event_id`         | ✓      | ✓       | ✓      | Unique event identifier.                     |
| `ts_event`         | ✓      | ✓       | ✓      | Timestamp of the triggering event.           |
| `ts_init`          | ✓      | ✓       | ✓      | Timestamp when event was created.            |

`to_dict()` returns a dictionary with the event class name in `type`. To restore an event, call
`from_dict()` on the matching class, for example `PositionClosed.from_dict(values)`.

Currency and PnL fields include currency codes. Register custom currencies with
`Currency.register(...)` before restoring events that use them. An unknown code raises `ValueError`.

### Tracing orders to positions

The `Cache` provides methods to navigate between orders and positions:

```python
# From a position, find all orders that contributed fills
orders = self.cache.orders_for_position(position.id)

# From an order, find the position it belongs to
position = self.cache.position_for_order(order.client_order_id)

# The opening order is stored directly on the position
opening_order_id = position.opening_order_id
```

## Account events

`AccountState` events represent balance and margin snapshots. They fire when:

- The venue reports an account update (through the execution client).
- The `Portfolio` recalculates account state after a position update (for margin accounts with
  `calculate_account_state` enabled).

Account state contains balances, margins, account type, and base currency. The `Portfolio`
subscribes to these events internally to maintain exposure and balance tracking. See
[`AccountState`](account_state.md) for the full field list.

## Related guides

- [Orders](../orders/) - Order types and state machine.
- [Positions](../positions.md) - Position lifecycle and PnL.
- [Execution](../execution/) - Execution flow and risk checks.
- [Strategies](../strategies.md) - Handler implementations in strategies.
- [Architecture](../architecture.md) - Data and execution flow patterns.
