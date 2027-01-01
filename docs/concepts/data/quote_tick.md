# QuoteTick

`QuoteTick` represents the top-of-book bid and ask for one instrument: the best available prices
and sizes at a specific event time.

## Fields

| Field           | Rust type      | Python type    | Required/default | Notes                                    |
| --------------- | -------------- | -------------- | ---------------- | ---------------------------------------- |
| `instrument_id` | `InstrumentId` | `InstrumentId` | Required         | Instrument for the quote.                |
| `bid_price`     | `Price`        | `Price`        | Required         | Best bid price.                          |
| `ask_price`     | `Price`        | `Price`        | Required         | Best ask price.                          |
| `bid_size`      | `Quantity`     | `Quantity`     | Required         | Quantity available at the best bid.      |
| `ask_size`      | `Quantity`     | `Quantity`     | Required         | Quantity available at the best ask.      |
| `ts_event`      | `UnixNanos`    | `int`          | Required         | Event timestamp in nanoseconds.          |
| `ts_init`       | `UnixNanos`    | `int`          | Required         | Initialization timestamp in nanoseconds. |

## Behavior

- Bid and ask prices must use the same precision.
- Bid and ask sizes must use the same precision.
- `extract_price(...)` returns the `BID`, `ASK`, or `MID` price and `extract_size(...)` returns the matching
  size. Any other price type is an error.
- `MID` results carry one extra digit of precision, capped at `FIXED_PRECISION`.
- Quote bars can use `BID`, `ASK`, or `MID` price types.

## Spread quotes

For an aggregated spread, each leg contributes its price multiplied by its signed ratio.
A positive ratio uses the leg bid for the spread bid and the leg ask for the spread ask.
A negative ratio reverses those execution sides.

Net leg prices use exact fixed-point arithmetic, preserving precision when large opposing leg
contributions cancel. The spread bid rounds down and the ask rounds up, including for negative
spread prices. The data engine rounds on the spread instrument's registered tick scheme, or on its
price increment when the instrument names no registered scheme, and follows an updated instrument.
It uses the ticks that the spread price precision can represent. A scheme with negative ticks uses
its own grid. Otherwise the grid is mirrored around zero, and rounding toward zero can cross it. The
engine suppresses a quote when a side has no eligible tick, or when the bid or ask falls outside the
instrument's `min_price` or `max_price`. If the engine cannot build the grid, the subscription keeps
the leg quotes and resumes pricing when it receives a valid spread instrument.

A `SpreadQuoteAggregator` built without a rounder rounds at the spread price precision. A fixed tick
rounder requires a tick representable at the spread price precision.

For option spreads, the data engine weights prices by leg vega. It uses the calculator's cached
`GreeksData` when available for every leg. These vegas must share one unit. Otherwise the calculator
computes percent vega weighted to a 30-day base for every leg, which needs each leg and its
underlying in the cache with their prices. Venue-reported `OptionGreeks` use a separate cache.

Vega pricing applies a calculated width around the exact net midpoint of the legs. The aggregator
converts each leg's vega to a decimal and combines the nonzero leg widths as an exact fraction.
It rounds the bid down and the ask up to the nearest eligible ticks. If the rounded prices are
equal, the aggregator keeps the bid at the locked price and moves the ask up one tick.

The aggregator uses net leg pricing and starts the vega pricing timeout at the quote's `ts_event`
if any leg lacks a nonzero, finite vega representable as a decimal or all leg quotes have zero width.
Vega pricing resumes for a quote whose `ts_event` is at or after the end of the timeout.

Aggregation suppresses a quote if a finite price cannot be represented or a leg size is undefined.
It logs a warning when the failure reason changes and a message once when construction recovers.

The executable spread size on each side is the smallest available leg size on its execution side
divided by the absolute leg ratio. The aggregator rounds that quantity down to the spread's size
precision. A spread with zero size precision reports only whole packages.

## Example

```rust tab="Rust"
use nautilus_core::UnixNanos;
use nautilus_model::{
    data::QuoteTick,
    identifiers::InstrumentId,
    types::{Price, Quantity},
};

let quote = QuoteTick::new(
    InstrumentId::from("AUD/USD.SIM"),
    Price::from("0.65000"),
    Price::from("0.65002"),
    Quantity::from("1000000"),
    Quantity::from("1200000"),
    UnixNanos::from(1_000_000_000),
    UnixNanos::from(1_000_000_100),
);
```

```python tab="Python"
from nautilus_trader.model import InstrumentId
from nautilus_trader.model import Price
from nautilus_trader.model import Quantity
from nautilus_trader.model import QuoteTick

quote = QuoteTick(
    instrument_id=InstrumentId.from_str("AUD/USD.SIM"),
    bid_price=Price.from_str("0.65000"),
    ask_price=Price.from_str("0.65002"),
    bid_size=Quantity.from_int(1_000_000),
    ask_size=Quantity.from_int(1_200_000),
    ts_event=1_000_000_000,
    ts_init=1_000_000_100,
)
```

## Related guides

- [OrderBookDepth](order_book_depth.md) covers variable-depth snapshots with top levels.
- [Bars and aggregation](index.md#bars-and-aggregation) covers quote-to-bar aggregation.
- [Python API reference](/docs/python-api-latest/model/data.html) lists Python members.
