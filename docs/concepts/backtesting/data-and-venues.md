# Backtest Data and Venues

## Data

Historical data advances the backtest clock, updates simulated market state, and drives strategy
callbacks. The venue's `book_type` determines which data can update the matching book, so the
configuration must match the available data.

Order book data exposes more execution detail than quotes, trades, or bars. But even a recorded book cannot
show how a simulated order would have changed the market. NautilusTrader supports the following data in
descending order of detail:

```mermaid
flowchart LR
    L3["L3 Order Book<br/>(market-by-order)"]
    L2["L2 Order Book<br/>(market-by-price)"]
    L1["L1 Quotes<br/>(top of book)"]
    T["Trades"]
    B["Bars"]

    L3 --> L2 --> L1 --> T --> B

    style L3 fill:#2d5a3d,color:#fff
    style L2 fill:#3d6a4d,color:#fff
    style L1 fill:#4d7a5d,color:#fff
    style T fill:#5d8a6d,color:#fff
    style B fill:#6d9a7d,color:#fff
```

More granular data exposes more of the recorded queue and depth, while less granular data requires
more simulation assumptions.

- **L3 order book data (market-by-order)**: Individual orders at each recorded price level.
- **L2 order book data (market-by-price)**: Aggregate size at each recorded price level.
- **L1 quote ticks (market-by-price)**: Best bid and ask prices and sizes.
- **Trade ticks**: Recorded executions.
- **Bars**: Aggregated price and volume over fixed intervals.

### Choosing data: cost vs. accuracy

Bar data can be sufficient for early strategy development and is often cheaper and easier to get than tick or
order book data. It cannot establish intrabar price order, spread, depth, or queue position, so
execution-sensitive strategies need more granular validation.

:::tip
Start with bars to test the core signal when appropriate. Move to quotes, trades, or depth data
before relying on results that depend on spread, exact intrabar order, tight exits, or queue
position.
:::

### Session boundaries

To expire `DAY` orders, include one of the following events for each instrument at session end:

- An `InstrumentStatus` with action `CLOSE` or `POST_CLOSE`. This also stops matching until a
  `PRE_OPEN` or `TRADING` status reopens the market.
- An `InstrumentClose` with type `END_OF_SESSION`. This reports a closing price without changing
  the market status.

The matching engine expires the unfilled quantity of each working `DAY` order. A delayed report
uses the event time to select orders, so it leaves later orders alone. An older status cannot
override a newer market state.

Use `PAUSE`, `HALT`, or `SUSPEND` for an interruption within the session. The matching engine does
not infer a session boundary from a change of date, a daily bar, or a settlement price.

## Venues

When initializing a backtest venue, specify its internal order `book_type` for execution processing:

- `L1_MBP`: Level 1 market-by-price (default). Only the top level of the order book is maintained.
- `L2_MBP`: Level 2 market-by-price. Order book depth is maintained, with a single order aggregated
  per price level.
- `L3_MBO`: Level 3 market-by-order. Order book depth is maintained, with all individual orders
  tracked as provided by the data.

The `book_type` determines which data updates book state and drives matching. For data that does
not apply to the selected book:

- The matching engine ignores it for book and price updates.
- The outer backtest clock still advances.
- Strategies still receive subscribed data through the data engine.

Precision validation depends on the matching path. For example, a bar ignored by an L2 or L3 venue
returns before executable-bar precision checks.

| Data type         | L1_MBP            | L2_MBP            | L3_MBO            |
| ----------------- | ----------------- | ----------------- | ----------------- |
| `QuoteTick`       | Updates book      | *Ignored*         | *Ignored*         |
| `TradeTick`       | Triggers matching | Triggers matching | Triggers matching |
| `Bar`             | Updates book      | *Ignored*         | *Ignored*         |
| `OrderBookDelta`  | *Ignored*         | Updates book      | Updates book      |
| `OrderBookDeltas` | *Ignored*         | Updates book      | Updates book      |
| `OrderBookDepth`  | Updates book      | Updates book      | Updates book      |

The data's granularity must match the order `book_type`. Nautilus **cannot generate higher granularity
data** (L2 or L3) from lower-level data such as quotes, trades, or bars.

:::warning[L2 and L3 book data]
For `L2_MBP` or `L3_MBO`, supply order book deltas or `OrderBookDepth` snapshots for each instrument
with market data, including instruments with only `InstrumentStatus` or `InstrumentClose` events.
The engine rejects the run unless the current batch contains book data for that instrument or the
engine has already processed its book data during the run.

Check that the replay window includes usable depth. Book data before the start time can pass validation
for the current batch, but the engine skips it during replay. Quotes and bars do not update the book,
so orders can remain unfilled.
:::

:::warning[L1 ignores order book deltas]
When using `L1_MBP` (the default), order book deltas are ignored by the matching engine. If you
subscribe to order book deltas, set the venue `book_type` to `L2_MBP` or `L3_MBO`. This also applies
to sandbox execution, where the matching engine uses the same `book_type` configuration.
:::
