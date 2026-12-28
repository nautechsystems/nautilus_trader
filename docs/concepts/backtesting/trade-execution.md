# Trade-Based Execution

Trade ticks trigger matching by default when a venue has `trade_execution=True`. A trade provides
evidence that liquidity traded at its price, so it can fill resting orders on the passive side.

Set `trade_execution=False` to use trades as strategy data without treating them as execution
liquidity for ordinary resting orders:

```python
from decimal import Decimal

from nautilus_trader.config import BacktestVenueConfig
from nautilus_trader.execution import MakerTakerFeeModel
from nautilus_trader.model import AccountType
from nautilus_trader.model import BookType
from nautilus_trader.model import OmsType

venue = BacktestVenueConfig(
    name="SIM",
    oms_type=OmsType.NETTING,
    account_type=AccountType.CASH,
    book_type=BookType.L1_MBP,
    starting_balances=["100_000 USD"],
    trade_execution=False,
    fee_model=MakerTakerFeeModel(
        maker_rate=Decimal("0"),
        taker_rate=Decimal("0"),
    ),
)
```

When trade execution is disabled, behavior depends on the venue's book type:

- With L1 data, accepted trade ticks update the L1 book but skip matching and maintenance. Later
  quote ticks or executable bars drive that work.
- With L2 or L3 data, accepted trade ticks advance `LastPrice` and run trailing-stop maintenance
  for all trigger types. They can trigger `LastPrice` stop orders, which fill against existing book
  liquidity. The tick does not match resting limits or trigger stop orders that use other trigger
  types. It also runs enabled GTD expiry and instrument-expiration checks.

## Trade-driven matching

The engine temporarily moves its matching references to the trade price:

- A `SELL` trade can match resting BUY orders.
- A `BUY` trade can match resting SELL orders.
- A `NO_AGGRESSOR` trade can affect both sides because the passive side is unknown.

L1 trades update both simulated top-of-book levels to the trade price and size. L2 and L3 depth books stay
unchanged. Only the matching core's transient bid, ask, and last prices move for the iteration.

### Fill determination

When a trade triggers a limit fill:

- With L1 data, the engine uses the trade's volume even when the simulated book contains the trade price.
  Resting maker orders fill at their limit price. Taker orders use the trade price when it satisfies their
  limit. If the trade price does not satisfy their limit, they keep the limit-price fallback.
- With L2 or L3 data, the engine fills against crossed book levels. If the book does not represent
  the trade price, it can create a trade-driven fill at the order's limit price.
- A trade-driven fill is capped at `min(order.leaves_qty, trade.size)`.

Trade-size consumption depends on `liquidity_consumption`:

- With `False`, the same trade size can support more than one order during an iteration.
- With `True`, trade-driven fills share a consumption counter, so their total cannot exceed the
  unconsumed trade size.

**L1 trade budget**: With consumption enabled, each trade has a fresh budget, including successive
trades with the same price and size. The budget applies to limit fills on both sides and persists
across matching and settlement passes until fresh market data replaces it. Once exhausted, L1
fills do not fall back to book liquidity.

For example, with L2 or L3 data, a `SELL` trade at 100.00 can fill a BUY LIMIT at 100.05. If no book
level represents that fill, the engine uses 100.05 rather than granting the better trade price.

**Sweeps across price levels**: Trade ticks do not identify the aggressive order, so the engine matches
each tick separately. Simulated fills on earlier ticks do not reduce the volume of later ticks from the
same sweep. Orders can therefore fill at levels the sweep would no longer reach.

### Matching-state restoration

After the iteration, the engine restores matching references from the available market baseline:

- With L2 or L3 data, the depth book stays the independent source of bid and ask state.
- With an L1 quote baseline, the non-aggressor side is restored from the latest quote.
- With trade-only L1 data, no quote baseline exists to restore, so the latest trade continues to define the
  available top-of-book state. Each trade sets the non-aggressor side to its own price, so it never matches
  resting orders at an earlier trade's price.

This distinction matters when interpreting a stream of trades without quotes. Repeated trades can
move the simulated L1 state, but quote-backed L1 matching does not progressively discard the
non-aggressor side of the latest quote.

## Aggressor sides

The **aggressor** is the participant that crossed the spread:

- `SELL`: A seller hit the bid. The trade can fill a resting BUY order.
- `BUY`: A buyer lifted the ask. The trade can fill a resting SELL order.
- `NO_AGGRESSOR`: The data does not identify the aggressor. The engine considers both sides where
  the feature requires a side.

A known aggressor side does not provide evidence for passive orders on the same side.

## Combining book and trade data

Book updates establish the spread and visible depth. Trade ticks provide execution evidence between
those updates. This is useful when depth snapshots are throttled and a trade occurs at a price that
the latest snapshot does not contain.

Use the two feeds with care:

- A trade must have the opposite aggressor side to fill a resting order.
- A book update can cross an order independently of a trade.
- A fill at a missing trade-price level uses the trade-driven quantity cap.
- With consumption enabled, the engine accounts for trade volume already removed from an L2 or L3
  book before triggered orders consume the remaining depth.

## Queue position tracking

Set `queue_position=True` with `trade_execution=True` to track displayed quantity ahead of each
LIMIT order:

```python
from decimal import Decimal

from nautilus_trader.execution import MakerTakerFeeModel

venue = BacktestVenueConfig(
    name="SIM",
    oms_type=OmsType.NETTING,
    account_type=AccountType.MARGIN,
    book_type=BookType.L2_MBP,
    starting_balances=["100_000 USD"],
    trade_execution=True,
    queue_position=True,
    fee_model=MakerTakerFeeModel(
        maker_rate=Decimal("0"),
        taker_rate=Decimal("0"),
    ),
)
```

### Sandbox configuration

Sandbox paper trading uses the same matching-engine flags. Pass them on `SandboxExecutionClientConfig`
(defaults stay off, matching current sandbox behavior):

```python
from decimal import Decimal

from nautilus_trader.adapters.sandbox import SandboxExecutionClientConfig
from nautilus_trader.execution import MakerTakerFeeModel
from nautilus_trader.model import BookType
from nautilus_trader.model import Money
from nautilus_trader.model import Venue

config = SandboxExecutionClientConfig(
    venue=Venue("BINANCE"),
    starting_balances=[Money.from_str("10_000 USDT")],
    book_type=BookType.L2_MBP,
    trade_execution=True,
    queue_position=True,
    liquidity_consumption=True,
    fee_model=MakerTakerFeeModel(
        maker_rate=Decimal("0.001"),
        taker_rate=Decimal("0.001"),
    ),
)
```

The sandbox `venue` must match the data client's instrument venue, and the
strategy must subscribe to trades (and L2/L3 deltas when using depth).

### Sandbox liquidation

Set `liquidation_enabled=True` to close a margin account's positions when equity in a settlement currency
falls to or below its maintenance margin multiplied by `liquidation_trigger_ratio` (default `1.0`). The
check and the closing orders are the same as for a backtest venue with these options. Liquidation is off
by default and does not apply to frozen accounts.

The sandbox checks the account when quotes, trades, bars, or mark prices arrive for the venue, and after
a fill updates the account. A backtest checks once per timestamp, after all data and orders at that
timestamp settle. Results can differ when several events share a timestamp: for example, when two bars
close together, the sandbox can liquidate a hedged account after the first of them.

Positions are valued at the mark price, then the quote, the last trade, and the last bar close. The
sandbox leaves out late mark prices, and quotes, trades, and bars which are late, have a mismatched
precision, come from requested history, or arrived before a restart. Only a position opened by an order
before any live market data starts from the cached quote and trade which that order fills against.
`trade_execution=False` and `bar_execution=False` do not exclude trades and bars from valuation. A price
has no age limit, so keep the mark price feed running once it has started. If a position has no price, for
example with only order book data, its settlement currency is not checked, and the sandbox logs a warning
once.

After a restart, the sandbox closes a position only once the order book of its instrument changes. If
the book could not fill a closing order completely, the sandbox tries again once the side which the close
needs has a new price level or more size at one.

For each instrument that settles in that currency, open orders are canceled before its positions are
closed. Set `liquidation_cancel_open_orders=False` to keep them. Orders which have not reached the
matching engine remain, such as orders delayed by a latency model or held by the order emulator, and can
open a position again.

Liquidation needs the cached positions to show what an account holds and is worth. The sandbox logs a
warning and does not liquidate an account in any of these cases:

- **Base currency**: the account has a `base_currency` and holds a position which settles in another
  currency, because its margin converts to the base currency while the position does not. Leave
  `base_currency` unset to trade such instruments. A backtest venue never liquidates those positions.
- **Futures-style options**: the account holds one, because the sandbox does not settle their variation.
- **Shared positions**: fills of the account and another one reached the same position. A NETTING position
  ID combines instrument and strategy, not account, so use a separate strategy for each account. The
  sandbox rejects an order, with its whole order list, which would fill into an open position of another
  account. Orders already resting or a client without liquidation can still do so. If that happens while
  a closing fill is queued, the sandbox cancels the closing order instead. Liquidation then resumes once
  each account has closed what it filled. The sandbox accepts orders which do that, but cannot recognize a
  position which another account closed or flipped before a restart.
- **Shared accounts**: more than one execution client uses the account. Set a different `account_id` for
  each client.

### Queue lifecycle

1. On acceptance, a LIMIT order snapshots same-side displayed size at its price.
1. Correct-side trades at that price reduce the quantity ahead.
1. The order becomes fill-eligible when the quantity ahead reaches zero.
1. Only trade volume beyond the cleared queue is available to fill on that tick.

For example:

1. The bid at 100.00 contains 100 units.
1. A BUY LIMIT for 50 units joins with 100 units ahead.
1. A `SELL` trade for 80 units reduces the queue ahead to 20.
1. A `SELL` trade for 30 units clears the queue and leaves 10 units available to fill.
1. The next correct-side trade can fill the remaining order quantity.

### Book changes

For L2 books and aggregate L3 updates:

- A DELETE clears the price level and its queue.
- An UPDATE caps quantity ahead at the level's new displayed size.
- A completed book snapshot rebases each tracked queue position against the new visible quantity at its price.
  Quantity ahead is capped at the snapshot size. Newly added liquidity does not move an existing simulated
  order further back. Snapshot batches may start with a `F_SNAPSHOT` clear and finish with a later `F_LAST`
  delta.
- A `BookDepth` replacement applies the same rebase rule after the full depth replacement.

For L3 MBO books:

- A per-order DELETE advances the queue by that order's remaining tracked size.
- A size decrease advances the queue by the difference.
- A size increase keeps the larger order ahead.
- A price change removes the book order from the tracked queue.
- A completed book snapshot keeps only surviving tracked order IDs ahead, each capped at its previous
  quantity.

### Order modifications

Changing a simulated order's price resets its queue position at the new level. By default, a quantity-only
change keeps the progress already made.

Pass an `OrderPriorityResetPolicy` from `nautilus_trader.execution` as `order_priority_reset_policy` on
`BacktestVenueConfig`, `SandboxExecutionClientConfig`, or `BacktestEngine.add_venue()`:

| Policy                       | Quantity-only decrease | Quantity-only increase |
| ---------------------------- | ---------------------- | ---------------------- |
| `PRICE_CHANGE` (default)     | Preserve               | Preserve               |
| `PRICE_OR_QUANTITY_INCREASE` | Preserve               | Reset                  |
| `ANY_MODIFY`                 | Reset                  | Reset                  |

Each successful `ModifyOrder` command applies the policy to the remaining resting order.
`PRICE_OR_QUANTITY_INCREASE` also resets priority when the limit or trigger price changes.
`ANY_MODIFY` resets priority even when the command leaves quantity and prices unchanged.
A reset moves the order behind other simulated orders at its price, even with `queue_position=False`.
With queue tracking enabled, it also snapshots the displayed quantity ahead again.
Rejected modifications and automatic quantity updates, such as contingent order quantity synchronization,
preserve priority.

`ANY_MODIFY` models the queue reset on amendments documented by
[Binance USD-M](https://developers.binance.com/docs/derivatives/usds-margined-futures/trade/rest-api/Modify-Order).
`PRICE_OR_QUANTITY_INCREASE` matches
[Kraken spot's quantity-only amendment rules](https://docs.kraken.com/exchange/guides/general/amends#queue-priority).

### L1 queue tracking

With `BookType.L1_MBP`, trade ticks reduce quantity ahead while quotes provide price-move and
displayed-size evidence:

- A move away through the order's price clears the queue.
- A move toward the order preserves the queue.
- A return to a previously visible level caps quantity ahead at the new displayed size.
- A quote at the order's price caps quantity ahead at the same-side displayed size.
- A displayed-size increase preserves queue progress.
- An order behind the BBO stays pending until a quote reaches its price or a trade crosses it.

### Limitations

- Queue tracking applies only to `LIMIT` orders.
- Each simulated order has an independent queue estimate.
- The initial estimate is limited to book state visible at acceptance.
- Historical data cannot reveal hidden orders or all venue-specific priority rules.

:::warning[Unknown aggressor side]
`NO_AGGRESSOR` trades reduce queues on both sides. This can clear a queue and fill an order
earlier than reality, so it is optimistic from the strategy's execution perspective.
:::
