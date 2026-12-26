# Bar-Based Execution

Bar data records the open, high, low, close, and volume for an interval. It does not record when each price
occurred within that interval or whether the high preceded the low. Bar-based execution thus simulates a
plausible intrabar path rather than reconstructing the original trades.

NautilusTrader converts each execution bar into synthetic market updates for an L1 order book.
Resting orders match as those updates move through the bar.

## Bar timestamp convention

:::warning
For execution simulation, each bar's initialization timestamp (`ts_init`) must represent the
**close of the interval**. This prevents the complete bar from becoming visible before it formed.
:::

The event timestamp (`ts_event`) may represent the open or close, depending on the data source:

- For bars timestamped at the close, set `ts_init` to the same timestamp.
- For bars timestamped at the open, set `ts_init = ts_event + interval_ns`. For example, add
  `60_000_000_000` nanoseconds for one-minute bars.

If an adapter provides a setting such as `bars_timestamp_on_close=True`, prefer it so stored data
uses the expected convention.

For custom data, populate `ts_event` and `ts_init` before constructing `Bar` objects, encoding Arrow
record batches, writing a catalog, or calling `add_data()`. The `BarDataWrangler` consumes explicit
timestamp fields and does not expose a `ts_init_delta` argument. Verify the result on a small sample
before running a backtest.

## Processing bar data

Bar execution applies only when:

- The venue has `bar_execution=True`.
- The venue uses `BookType.L1_MBP`.
- The bar has an external aggregation source.
- The bar's price type is `LAST`, `BID`, `ASK`, or `MID`.

Internally aggregated bars and bars sent to L2 or L3 venues still reach subscribed strategies. These bars do
not update the matching engine's book or trigger matching.

`INDEX` bars and index price updates reach strategies as reference data. They cannot select an execution
bar type, change the executable book, or fill resting orders.

Implicit unrealized PnL, portfolio valuation, and liquidation prices exclude `INDEX` bar closes.
For explicit index valuation, read an index price from the cache and pass it to
`portfolio.unrealized_pnl(instrument_id, price=price)`.

:::warning[Time bars required for bar execution]
For L1 venues with `bar_execution=True`, `BacktestEngine.run()` raises `RuntimeError` if an executable
external bar uses a non-time aggregation, such as `TICK`, `VOLUME`, or `VALUE`.
Set `bar_execution=False` to use these bars without bar-based fills.

For `BacktestNode`, set `BacktestRunConfig.raise_exception=True` to propagate the error.
Otherwise, the node logs the error and omits the failed run's result.
:::

For each applicable bar, the engine:

1. Selects the most granular configured bar type for the instrument.
1. Splits the bar volume across four synthetic updates.
1. Processes the open, high, and low in the configured order, then the close.
1. Matches orders after each synthetic update.
1. Dispatches the complete bar to actors and strategies.

Orders already resting at the start of the bar can thus fill at an intermediate OHLC point. Orders submitted
from `on_bar` arrive only after all four points for that bar have been processed.

## OHLC price simulation

The engine splits the bar volume evenly across the four price points. It assigns any remainder to
the close so the synthetic updates preserve total volume. If one quarter of the volume is below the
instrument's minimum `size_increment`, each point uses the minimum increment.

The venue's `bar_adaptive_high_low_ordering` option controls the intrabar path:

- With `False` (the default), each bar uses `Open -> High -> Low -> Close`.
- With `True`, the engine visits the extreme closest to the open first:
  - If the open is closer to the high, it uses `Open -> High -> Low -> Close`.
  - If the open is closer to the low, it uses `Open -> Low -> High -> Close`.

The adaptive path is a **deterministic heuristic**, not a reconstruction of the actual trade sequence.
Its accuracy depends on the market, interval, and data source. An
[exploratory EUR/USD analysis](https://gist.github.com/stefansimik/d387e1d9ff784a8973feca0cde51e363)
motivates the distance heuristic but does not establish a general accuracy rate.

The first visited level determines which order can fill first. Thus, the path matters when a protective stop
and a profit target lie inside the same bar.

Configure adaptive ordering on the venue:

```python
from decimal import Decimal

from nautilus_trader.backtest import BacktestEngine
from nautilus_trader.config import BacktestEngineConfig
from nautilus_trader.execution import MakerTakerFeeModel
from nautilus_trader.model import AccountType
from nautilus_trader.model import Money
from nautilus_trader.model import OmsType
from nautilus_trader.model import Venue

engine = BacktestEngine(BacktestEngineConfig())
engine.add_venue(
    venue=Venue("SIM"),
    oms_type=OmsType.NETTING,
    account_type=AccountType.CASH,
    starting_balances=[Money.from_str("10_000 USDT")],
    bar_adaptive_high_low_ordering=True,
    fee_model=MakerTakerFeeModel(
        maker_rate=Decimal("0"),
        taker_rate=Decimal("0"),
    ),
)
```

## Replay LAST bars as trades

Use `Bar::to_trade_ticks` in Rust or `Bar.to_trade_ticks` in Python to replay LAST bars as
synthetic trades. Subscribed strategies receive the ticks, and `GreeksCalculator` can use the
cached LAST price when a midpoint is unavailable.

For a tick-only run, use an `L1_MBP` venue. Use bars whose price and volume precisions match the
instrument's `price_precision` and `size_precision`. The size increment must use the bar volume's
precision.

After registering the instrument with the backtest engine, convert its bars in replay order.

```python
ticks = [tick for bar in bars for tick in bar.to_trade_ticks(instrument.size_increment)]
if ticks:
    engine.add_data(ticks)
```

- The converter uses a fixed open, high, low, close order regardless of `bar_adaptive_high_low_ordering`.
  Low volumes can omit earlier prices. The final tick carries the close when at least one size
  increment fits. Only bars that emit ticks refresh the cached LAST price.
- The ticks keep both bar timestamps. Follow the [bar timestamp convention](#bar-timestamp-convention)
  and preserve the returned tick order. To avoid duplicate trade IDs within an instrument, use one
  source bar stream per instrument with unique `(ts_event, ts_init)` pairs.

The ticks have `NO_AGGRESSOR` and, with `trade_execution=True`, can fill resting orders on either
side. Set `trade_execution=False` to skip ordinary trade-driven matching. Accepted ticks still
update the L1 book. Adding the source bars as execution data can apply the same price moves and
volume twice. See [trade-based execution](trade-execution.md) for venue behavior.

## Order submission timing

Bar N's OHLC sequence runs before `on_bar(N)`. Without a latency model, an order submitted from
`on_bar` settles immediately against the book left at bar N's close.

A latency model delays the order's effective arrival. Once the command reaches its arrival
timestamp, the engine can release it from the venue's latency queue in two ways:

- **Instrument market data**: Exchange-routed data for the order's instrument releases the command. With
  bar-only data and no intervening timer events, the first bar at or after arrival completes its OHLC sweep
  before the order settles. Thus, the order sees that bar's close. Quote or trade ticks can release it earlier
  against the book state they establish.
- **Unrestricted settlement**: Points such as actor or strategy timers, funding-rate settlement,
  or shutdown drains release all commands due at that time.

Market data for another instrument does not release the delayed command against stale book state.
Portfolio snapshot timers for daily equity curves and `PortfolioConfig.snapshot_interval_ms` samples
do not release older delayed commands.

```python
from decimal import Decimal

from nautilus_trader.execution import MakerTakerFeeModel
from nautilus_trader.execution import StaticLatencyModel

engine.add_venue(
    venue=Venue("SIM"),
    oms_type=OmsType.NETTING,
    account_type=AccountType.CASH,
    starting_balances=[Money.from_str("10_000 USDT")],
    fee_model=MakerTakerFeeModel(
        maker_rate=Decimal("0"),
        taker_rate=Decimal("0"),
    ),
    latency_model=StaticLatencyModel(base_latency_nanos=1_000_000_000),
)
```

:::warning[Next-bar-open fills and look-ahead]
The engine does not provide a native next-bar-open fill mode. A strategy can form a signal from a completed
prior bar without look-ahead. But the engine processes the next bar's open before it dispatches that bar. If a
strategy uses the current bar's open from its `on_bar` callback, it introduces look-ahead. With bar-only data,
latency normally causes settlement against a later book state, not the next open.
:::

## Internal bar aggregation timing

Backtests assign ticks to time bars by `ts_init`. At the scheduled close, `LEFT_OPEN` includes
the tick in the closing bar. `RIGHT_OPEN` assigns it to the next bar. Eligible tick-fed
`RIGHT_OPEN` bars close before replay delivers data at the scheduled close.

In `DataEngineConfig`, `time_bars_build_delay` shifts the scheduled boundaries of internally
aggregated time bars by the specified number of microseconds. For composite bars and streaming
batches, see [boundary ticks and callback order](../data/index.md#boundary-ticks-and-callback-order).
