# Synthetics

A **synthetic instrument** uses a formula to combine prices from instruments on one or more venues.
Nautilus calculates the price locally and assigns the instrument an ID of the form `{symbol}.SYNTH`.

A `DataActor` or `Strategy` can subscribe to synthetic quotes and trades. You can also build bars
from these ticks or use synthetic prices to trigger emulated orders.

:::info
You can use synthetic instruments for analysis, but you cannot trade them directly.
Nautilus may support trading their components based on synthetic prices in the future.
:::

## Formula language

Nautilus evaluates the formula with its built-in expression engine and converts the numeric result
to a `Price`.

### Supported syntax

Use each component's raw `InstrumentId`, including any `/` or `-` characters.

| Construct           | Example                                        | Notes                                                                 |
| ------------------- | ---------------------------------------------- | --------------------------------------------------------------------- |
| Component reference | `BTCUSDT.BINANCE`                              | Use the raw `InstrumentId` text.                                      |
| Component reference | `AUD/USD.SIM`                                  | IDs containing `/` are valid.                                         |
| Component reference | `ETH-USDT-SWAP.OKX`                            | IDs containing `-` are valid.                                         |
| Numeric literal     | `1`, `0.5`, `1.2e-3`                           | Evaluated with `f64` semantics.                                       |
| Boolean literal     | `true`, `false`                                | Used in conditions and logical expressions.                           |
| Parentheses         | `(a + b) / 2`                                  | Use parentheses to override precedence.                               |
| Unary operators     | `-x`, `!flag`                                  | Unary `-` negates numbers. Unary `!` negates booleans.                |
| Binary operators    | `+ - * / % ^`, `== !=`, `< <= > >=`, `&& \|\|` | Arithmetic is numeric. Logical operators are boolean.                 |
| Local assignment    | `spread = a - b; spread / 2`                   | Statements run from left to right. The formula must end with a value. |
| Comments            | `// line`, `/* block */`                       | Comments are ignored.                                                 |

An exact ID takes precedence over a numeric literal or a legacy alias. If a component has the ID
`1.2`, the formula `1.2` returns its price.

Legacy aliases replace `-` with `_`. The compiler rejects ambiguous aliases. For example, if both
`A-B_C.SIM` and `A_B-C.SIM` are components, use their raw IDs instead of the shared alias `A_B_C.SIM`.

### Operator precedence

| Level   | Operators            | Notes                                                        |
| ------- | -------------------- | ------------------------------------------------------------ |
| Highest | `^`                  | Exponentiation. Right associative.                           |
|         | Unary `-`, unary `!` | `-2 ^ 2` evaluates as `-(2 ^ 2)`.                            |
|         | `*`, `/`, `%`        | Multiplication, division, and modulo.                        |
|         | `+`, `-`             | Addition and subtraction.                                    |
|         | `<`, `<=`, `>`, `>=` | Numeric comparisons.                                         |
|         | `==`, `!=`           | Equality and inequality. Both sides must have the same type. |
| Lowest  | `&&`, `\|\|`         | Boolean operators.                                           |

Assignments are not expression operators. Separate statements with `;`, and make the last
statement the value you want the synthetic to produce.

### Built-in functions

| Function | Signature                              | Notes                                                                                                     |
| -------- | -------------------------------------- | --------------------------------------------------------------------------------------------------------- |
| `abs`    | `abs(x)`                               | Absolute value.                                                                                           |
| `ceil`   | `ceil(x)`                              | Ceiling.                                                                                                  |
| `floor`  | `floor(x)`                             | Floor.                                                                                                    |
| `round`  | `round(x)`                             | Round to the nearest integer using Rust `f64` rules.                                                      |
| `min`    | `min(x1, x2, ...)`                     | Accepts one or more numeric arguments.                                                                    |
| `max`    | `max(x1, x2, ...)`                     | Accepts one or more numeric arguments.                                                                    |
| `if`     | `if(condition, when_true, when_false)` | The condition must be boolean. Both branches must have the same type. Only the selected branch evaluates. |

### Type rules

- Component inputs are numeric.
- Arithmetic operators require numeric operands and return numeric results.
- `<`, `<=`, `>`, `>=` require numeric operands and return boolean results.
- `==` and `!=` accept any matching type (both numeric or both boolean) and return boolean
  results.
- `&&`, `||`, and unary `!` require boolean operands.
- `&&` and `||` short-circuit. The right-hand side evaluates only when needed.
- Local variables must be assigned before use.
- Local variable names must start with an ASCII letter or `_` and then use ASCII letters, digits,
  or `_`.
- The final formula result must be numeric. A formula that ends with an assignment or produces a
  boolean result is invalid for a synthetic instrument.

### Limits

The expression engine checks these limits when you create an instrument or change its formula.
[Quote prices](#quote-prices) have a separate limit on the number of combinations evaluated per tick.

| Limit           | Value | Description                                                                                     |
| --------------- | ----- | ----------------------------------------------------------------------------------------------- |
| Stack depth     | 32    | Maximum number of intermediate values on the evaluation stack.                                  |
| Local variables | 16    | Maximum number of distinct local variable names.                                                |
| Nesting depth   | 128   | Maximum syntax nesting and expression tree depth. The top-level expression counts as one level. |

A weighted sum of 8 components uses a peak stack depth of 3 and zero locals. A weighted sum of
N components builds a tree of depth N + 1, so the nesting depth limit caps a weighted sum at
127 components.

### Examples

```python
# Simple spread
formula = "BTCUSDT.BINANCE - ETHUSDT.BINANCE"

# Average of two FX pairs
formula = "(AUD/USD.SIM + NZD/USD.SIM) / 2"

# Reuse an intermediate value
formula = "spread = BTCUSDT.BINANCE - ETHUSDT.BINANCE; spread / 2"

# Conditional output
formula = "if(BTCUSDT.BINANCE > ETHUSDT.BINANCE, BTCUSDT.BINANCE, ETHUSDT.BINANCE)"
```

## Quote prices

The synthetic bid and ask are the lowest and highest formula results across all combinations of
component bids and asks. Nautilus rounds both to the synthetic's price precision.

For example, if `A.SIM` quotes `100/101` and `B.SIM` quotes `50/54`, the spread `A.SIM - B.SIM`
quotes `46/51`. Its bid is `100 - 54` and its ask is `101 - 50`.

Each combination uses one side per component, even for repeated references. Prices inside a
component's spread never enter the calculation.

Nautilus needs only **two evaluations** when it can tell whether increasing each component's price
raises or lowers the result. It recognizes addition, subtraction, negation, and scaling by positive
literals, as in `2 * A.SIM - B.SIM / 3` or `total = A.SIM + B.SIM; total / 2`.

Otherwise, Nautilus checks **all combinations**, including for ratios of components, function calls,
and conditionals. This calculation allows up to eight referenced components with unequal bid and ask
prices (256 combinations). Components with equal bids and asks do not count toward the limit.

Nautilus logs an error and skips the quote if it exceeds the limit or any evaluation produces an
invalid price. The limit does not apply to trades.

## Creating a synthetic instrument

Make sure the cache contains all component instruments. In your actor or strategy, subscribe to
quotes or trades for both the synthetic and each component.

This example subscribes to quotes for the spread between Bitcoin and Ethereum spot prices on Binance.

```python
from nautilus_trader.model import InstrumentId
from nautilus_trader.model import Symbol
from nautilus_trader.model import SyntheticInstrument

btc = InstrumentId.from_str("BTCUSDT.BINANCE")
eth = InstrumentId.from_str("ETHUSDT.BINANCE")

synthetic = SyntheticInstrument(
    symbol=Symbol("BTC-ETH:BINANCE"),
    price_precision=8,
    components=[btc, eth],
    formula=f"{btc} - {eth}",
    ts_event=self.clock.timestamp_ns(),
    ts_init=self.clock.timestamp_ns(),
)

self._synthetic_id = synthetic.id
self.add_synthetic(synthetic)
self.subscribe_quotes(synthetic.components)
self.subscribe_quotes(self._synthetic_id)
```

:::note
The synthetic instrument ID is `BTC-ETH:BINANCE.SYNTH`.
:::

Nautilus waits for a quote from every component. On each update, it combines the incoming quote
with the latest cached quotes for the other components. Synthetic trades follow the same rule
using only trade ticks.

## Updating formulas

After you call `update_synthetic`, active quote and trade subscriptions use the new formula on the
next component tick.

```python
synthetic = self.cache.synthetic(self._synthetic_id)
synthetic.change_formula("(BTCUSDT.BINANCE + ETHUSDT.BINANCE) / 2")
self.update_synthetic(synthetic)
```

To change components, build a new `SyntheticInstrument` with the same symbol and pass it to
`update_synthetic`. Subscribe to the new component feeds. Ticks from removed components no longer
trigger updates.

### Migrating stored formulas

**Before upgrading**, check stored formulas for [ambiguous aliases](#supported-syntax). Nautilus
recompiles formulas when it restores the cache from Redis or PostgreSQL. One ambiguous alias can
prevent the entire cache from loading, including orders and positions.

1. On the previous version, replace each ambiguous alias with the intended raw component ID.
   Earlier versions selected the first matching component in the list.
1. Call `change_formula` and `update_synthetic` as above to save each corrected formula.
1. Reload the cache on the previous version and verify the stored formulas before upgrading.

## Synthetic bars

Synthetic bars and any source bars require internal aggregation. For example,
`BTC-ETH:BINANCE.SYNTH-10-TICK-BID-INTERNAL` groups ten synthetic bid prices per bar.
Synthetic quotes and trades have unit size, so each tick contributes one unit of volume.

Renko bars keep their initial brick size. If you change the synthetic's price precision, unsubscribe
all consumers from that bar type, then resubscribe to use the new price increment.

PostgreSQL cannot store synthetic bars because the bar table requires a native instrument record.
If you select bars for persistence, writes fail. Nautilus still publishes and caches the bars in memory.

## Trigger instrument IDs

Set `trigger_instrument_id` to the synthetic ID to release an emulated order when the synthetic
price meets the trigger condition. The order itself targets `ETHUSDT.BINANCE`.

```python
from nautilus_trader.model import OrderSide
from nautilus_trader.model import Price
from nautilus_trader.model import Quantity
from nautilus_trader.model import TriggerType

order = self.order_factory.limit(
    instrument_id=InstrumentId.from_str("ETHUSDT.BINANCE"),
    order_side=OrderSide.BUY,
    quantity=Quantity.from_str("1.5"),
    price=Price.from_str("30000.00000000"),
    emulation_trigger=TriggerType.DEFAULT,
    trigger_instrument_id=self._synthetic_id,
)

self.submit_order(order)
```

## Performance

Nautilus compiles a formula when you create the instrument or change the formula. The expression
engine uses a fixed `f64` stack for each evaluation. The evaluation benchmarks below measure a
single calculation. A [synthetic quote](#quote-prices) can require up to 256 evaluations.

Measured on Apple M4 Pro, rustc 1.94.1, release profile (opt-level 3):

### Evaluation (hot path)

| Formula pattern                         | Time  |
| --------------------------------------- | ----- |
| `(A + B) / 2.0`                         | 12 ns |
| `A * 0.4 + B * 0.3 + C * 0.2 + D * 0.1` | 18 ns |
| `if(A > B, A - B, B - A)`               | 12 ns |
| `spread = A - B; mid = ...; mid + ...`  | 19 ns |
| `max(min(A, B * 20), abs(A - B))`       | 15 ns |

### Evaluation scaling (weighted sum)

| Components | Time  |
| ---------- | ----- |
| 2          | 14 ns |
| 4          | 18 ns |
| 8          | 28 ns |

### Compilation (cold path)

| Formula pattern  | Time   |
| ---------------- | ------ |
| Simple average   | 675 ns |
| 4-input weighted | 1.4 us |
| Conditional      | 1.0 us |
| With locals      | 1.3 us |
| Hyphenated IDs   | 755 ns |

## Error handling

Compilation rejects unknown symbols, ambiguous aliases, type errors, and formulas that exceed the
[compile-time limits](#limits). Evaluation rejects incorrect input counts and non-finite prices.
See [Quote prices](#quote-prices) for when Nautilus skips a quote.

See the
[`SyntheticInstrument` API Reference](/docs/python-api-latest/model/instruments.html#nautilus_trader.model.SyntheticInstrument)
for input requirements and exceptions.

## Related guides

- [Instruments](instruments/) - Instrument definitions and venue-specific instrument types.
- [Data](data/) - Market data types that reference instruments.
- [Orders](orders/) - Orders can use synthetic instrument IDs for emulation triggers.
