# Fill Prices and Matching

The backtest matching engine treats recorded order book and trade data as **immutable**: simulated
fills do not edit the historical book. This preserves the replayed market while requiring explicit
assumptions about whether the same displayed liquidity can fill more than one simulated order.

The engine provides two controls for those assumptions:

- `liquidity_consumption=True` tracks displayed size consumed by simulated fills.
- A fixed fill-model `random_seed` makes that model's probabilistic decisions repeatable.
  It does not configure randomness or execution ordering outside that model.

## Fill price determination

Fill prices depend on order type, liquidity side, book type, and the market state that caused the
match.

### L2 and L3 books

With depth data, market-style orders walk crossed book levels. A limit-style order receives crossed
book prices while acting as a taker and uses its limit price when acting as a maker.

| Order type             | Fill behavior                                                 |
| ---------------------- | ------------------------------------------------------------- |
| `MARKET`               | Walks crossed book levels as a taker.                         |
| `MARKET_TO_LIMIT`      | Fills the first executable level, then rests at that price.   |
| `LIMIT`                | Uses crossed levels as a taker or the limit price as a maker. |
| `STOP_MARKET`          | Walks crossed levels after triggering.                        |
| `STOP_LIMIT`           | Uses the limit-style rule after triggering.                   |
| `MARKET_IF_TOUCHED`    | Walks crossed levels after triggering.                        |
| `LIMIT_IF_TOUCHED`     | Uses the limit-style rule after triggering.                   |
| `TRAILING_STOP_MARKET` | Walks crossed levels after activation and triggering.         |
| `TRAILING_STOP_LIMIT`  | Uses the limit-style rule after activation and triggering.    |

A depth order can fill partially when the available crossed size is smaller than its remaining
quantity.

### L1 books

With an L1 book, the recorded market exposes only the best bid and ask:

| Order class                                                              | Fill behavior                                                                   |
| ------------------------------------------------------------------------ | ------------------------------------------------------------------------------- |
| `MARKET`, `MARKET_IF_TOUCHED`, `STOP_MARKET`, and `TRAILING_STOP_MARKET` | Use the market or trigger-price rule, then fill any residual one tick worse.    |
| `MARKET_TO_LIMIT`                                                        | Uses the best opposite quote, then rests the remainder at the first fill price. |
| Limit-style taker                                                        | Uses the best crossed quote or trigger-price rule, bounded by the limit price.  |
| Limit-style maker                                                        | Uses the limit price when matched by a trade or market move.                    |

After eligible market-style orders exhaust displayed L1 size, the engine fills the residual one
tick worse unless that price would:

- Cross the configured price-protection boundary.
- Cross the instrument's `min_price` or `max_price`.
- Reach a zero or negative price where the instrument does not allow one.

This **deterministic residual rule** is separate from probabilistic fill-model slippage.

Trade-driven matching has one additional rule. If a trade provides fill evidence at a price absent from the
book, the engine fills at the order's limit price. It caps that fill's quantity at the trade size. See
[trade-based execution](trade-execution.md#trade-driven-matching).

Fill models can change prices or provide a synthetic depth book. See
[fill models](fill-models.md).

### Triggered order fills with bars

Bar execution distinguishes a gap from an intrabar move when it triggers an order.

If the bar opens beyond the trigger, a market-style order fills at the simulated market price. For
example, a SELL stop at 100 can fill at 90 when the next bar opens at 90. A limit-style order uses
the same price when its limit allows it, and otherwise rests at its limit.

If the bar opens before the trigger and a later high, low, or close moves through it, the engine
uses the trigger price. For example:

1. A SELL stop has a trigger at 100.
1. The bar opens at 102.
1. The low reaches 98.
1. The order fills at 100.

The trigger price also applies to `STOP_LIMIT`, `LIMIT_IF_TOUCHED`, and `TRAILING_STOP_LIMIT` orders
when the limit allows it, even if the high, low, or close ends beyond the limit. For example, a SELL
stop-limit with a trigger at 95 and a limit at 94 fills at 95 when the low reaches 90. If the trigger
is outside the limit, the order rests at its limit after triggering.

A limit-style fill cannot exceed the size of the high, low, or close that triggers it. Any remainder
rests at the limit instead of filling one tick worse. This rule for limit-style orders does not apply
to post-only orders, orders already resting after a trigger, or fill models that supply their own
book or fill limit orders inside the spread.

This rule assumes a continuous move through the trigger. Use quote, trade, or order book data when
the strategy requires more precise gap and path behavior.

### Mark-price triggers

Orders with `trigger_type=MARK_PRICE` use `MarkPriceUpdate` data for triggering and trailing-stop
activation and repricing. Quote and trade prices do not substitute for a missing mark. The latest mark
remains valid until another mark replaces it or the engine resets; there is no age-based expiry.
Mark prices can use any precision supported by the build, including precision finer than the
instrument's tick size.

Marks supply no executable prices or liquidity. Triggered orders use the normal fill rules against
the executable market. Mark-triggered orders use market prices even during bar execution;
they do not use the bar trigger-price rule above. Mark-price bars do not drive execution.

### Trailing stops

Trailing-stop activation and repricing pause while the market is not open. After reopening, trailing
stops wait for accepted updates to the price sources they need. For `LAST_PRICE` with an activation
price, activation requires a fresh trade and fresh market data on the order's touch side.
Submission and modification checks still use the current market prices. These rules apply to
backtesting and the sandbox execution client.

## Price protection

**Price protection** limits how far `MARKET` and `STOP_MARKET` orders can walk the book. Configure the
offset as a number of instrument price increments:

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
    account_type=AccountType.MARGIN,
    book_type=BookType.L2_MBP,
    starting_balances=["100_000 USDT"],
    price_protection_points=100,
    fee_model=MakerTakerFeeModel(
        maker_rate=Decimal("0"),
        taker_rate=Decimal("0"),
    ),
)
```

The engine calculates the boundary at fill time:

- BUY: `ask + (points * price_increment)`
- SELL: `bid - (points * price_increment)`

For an instrument with a 0.01 price increment, 100 points allow a BUY to fill at most 1.00 above the current
ask. Levels beyond the boundary are excluded, so the order can stay partially filled.

- A market order gets its boundary when processed.
- A stop-market order gets its boundary when triggered, using the bid or ask at that time.

Set `price_protection_points=0` to disable protection.

## Order book immutability

A simulated fill never decrements the historical book. By default, each matching iteration can use
the full recorded size:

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
    liquidity_consumption=True,
    fee_model=MakerTakerFeeModel(
        maker_rate=Decimal("0"),
        taker_rate=Decimal("0"),
    ),
)
```

With `liquidity_consumption=True`, available size is the displayed size minus simulated consumption.
For L1 and L2 books, a change in displayed size resets consumption at that price. In L2, a `Delete`
with a specified side also resets consumption at that price, even if the level returns at the same size.

For L3 books, the engine tracks simulated consumption by displayed order.

- An add with a distinct order ID makes the new order available and preserves consumption for
  existing orders at that price.
- An incremental change to an order's displayed price or size resets its consumption.
- An unchanged order deleted and re-added within one batch event keeps its consumption.
  A completed deletion releases it.
- A snapshot preserves consumption for orders it restates with the same ID, side, price, and size.
- A snapshot carries consumption from orders it does not restate only while the total displayed size
  at that price stays the same. The next snapshot, fill, or trade that sees a different size drops
  the carry. A live clear resets L3 consumption.
- During a snapshot delivered in parts, the engine waits for `F_LAST` or the next live book update
  before filling against prices with outstanding consumption or orders that reuse a consumed ID.

### L1 passive fills

When an L1 market moves through a passive limit:

| `liquidity_consumption` | Remaining-quantity behavior                                           |
| ----------------------- | --------------------------------------------------------------------- |
| `False`                 | Fill the complete remaining order at its limit price.                 |
| `True`                  | Fill only the unconsumed displayed size and leave the remainder open. |

For example:

1. The ask is 100.10 for 50 units.
1. A BUY LIMIT for 1,000 units rests at 100.05.
1. The next ask is 100.00 for 30 units.
1. With consumption enabled, 30 units fill and 970 stay open.
1. Later updates can provide more fresh size.

### Trade consumption

A trade can provide executable size at a price absent from the current book. With consumption enabled,
trade-driven fills share that size instead of letting each order consume the full trade.

For L2 and L3 books, the triggering trade may already have consumed displayed depth. The engine
reserves that volume by price level before triggered orders use the remaining depth. A change
in the level's displayed size drops the reservation. The engine skips the reservation when a
newer book update already reflects the trade.

Engine liquidity consumption tracking applies to the recorded book. Synthetic books from built-in
models have no consumption tracking. A custom model can track consumption for its own synthetic books.

### Limitations

Consumption tracking estimates **available size**, not **order priority**. Set `queue_position=True` with
book and trade data for displayed-queue tracking, or use `prob_fill_on_limit` for a probabilistic
approximation.

Trade-driven fills are also opportunistic: a print proves that liquidity existed momentarily, not that it
stayed available after the recorded trade.

## Precision requirements

When the instrument's configured precision does not exceed the build's `FIXED_PRECISION`, the
matching engine accepts lower or equal precision on new orders and order updates. For example,
quantity `1` is valid for size precision 3, and price `100` is valid for price precision 2.

For these instruments, higher precision is rejected even when the extra decimals are zeros:
`1.0000` is invalid for size precision 3.

Fractional fills and quantity reductions keep exact values. A quantity `1` order partially filled for `0.500`
reports `0.500` filled and `0.500` remaining.

DeFi builds can use instrument precisions above `FIXED_PRECISION`. For those instruments, the
validated order fields listed below require **exact precision**: both precision 17 and precision 0
are rejected when the instrument requires 18. The listed market-data fields must match the
instrument's configured `price_precision` and `size_precision` exactly.

The outcome of invalid precision depends on where it enters the matching engine:

| Input            | Validated fields                                     | Invalid precision outcome                                    |
| ---------------- | ---------------------------------------------------- | ------------------------------------------------------------ |
| `QuoteTick`      | Bid and ask prices and sizes                         | Log a warning and skip the tick.                             |
| `TradeTick`      | Price and size                                       | Log a warning and skip the tick.                             |
| Executable `Bar` | Open, high, low, close, and volume                   | Log a warning and skip the bar.                              |
| New order        | Quantity, display quantity, price, and trigger price | Reject the order.                                            |
| Order update     | Quantity, price, and trigger price                   | Reject the modification.                                     |
| Generated fill   | Fill price and quantity                              | Normalize when compatible. Otherwise warn and skip the fill. |

The engine logs an error after **20 consecutive market-data precision mismatches**. With
`shutdown_on_error=True`, that error can request a normal backtest shutdown. A valid quote, trade,
or executable bar resets the consecutive-mismatch count.

`BacktestResult.summary["execution.skipped_precision_mismatch"]` records the total number of quotes,
trades, and bars skipped for precision mismatches as a decimal string. Resetting the engine clears
the total, and the summary omits the key when the count is zero.

**Bar volume**: `Bar.volume` must use the instrument's quantity units and size precision. Convert
provider-specific quote-volume fields before creating the bar.

Use the instrument factories to construct compatible values:

```python
price = instrument.make_price(raw_price)
quantity = instrument.make_qty(raw_quantity)
```

Also verify that the instrument definition matches the data source and that custom loaders preserve
the source precision.
