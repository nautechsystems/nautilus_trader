# Market-To-Limit

`FIX OrdType <40>=K` (Market With Left Over as Limit)

A *Market-To-Limit* order submits as a *Market* order. After the first fill, any unfilled quantity
rests as a *Limit* order at that fill price.

## Use cases

Use a *Market-To-Limit* order to take liquidity at the best available price without sweeping deeper
levels. This can suit thin books or larger orders where limiting further market impact matters. Any
remainder can stay unfilled if the market moves away from the first fill price.

## Example

**Example**: create a *Market-To-Limit* order on the Interactive Brokers
[IdealPro](https://www.interactivebrokers.com/support/faq/content/idealpro-35783809) Forex ECN to BUY 200,000 USD using JPY.

```rust tab="Rust"
use nautilus_model::{
    enums::{OrderSide, TimeInForce},
    identifiers::InstrumentId,
    types::Quantity,
};

let order = self.order().market_to_limit(
    InstrumentId::from("USD/JPY.IDEALPRO"),
    OrderSide::Buy,
    Quantity::from(200_000),
    Some(TimeInForce::Gtc), // optional (default GTC)
    None,                   // expire_time
    Some(false),            // reduce_only (default false)
    None,                   // quote_quantity (default false)
    None,                   // display_qty (default full display)
    None,                   // exec_algorithm_id
    None,                   // exec_algorithm_params
    None,                   // tags
    None,                   // client_order_id
);
```

```python tab="Python"
from nautilus_trader.model import InstrumentId
from nautilus_trader.model import MarketToLimitOrder
from nautilus_trader.model import OrderSide
from nautilus_trader.model import Quantity
from nautilus_trader.model import TimeInForce

order: MarketToLimitOrder = self.order_factory.market_to_limit(
    instrument_id=InstrumentId.from_str("USD/JPY.IDEALPRO"),
    order_side=OrderSide.BUY,
    quantity=Quantity.from_int(200_000),
    time_in_force=TimeInForce.GTC,  # <-- optional (default GTC)
    reduce_only=False,  # <-- optional (default False)
    display_qty=None,  # <-- optional (default None which indicates full display)
    tags=None,  # <-- optional (default None)
)
```

See the
[`MarketToLimitOrder` API reference](/docs/python-api-latest/model/index.html#nautilus_trader.model.MarketToLimitOrder)
for further details.

## Related guides

- [Orders](index.md) - Order concepts, execution instructions, and the order factory.
- [Execution](../execution/) - How orders reach the venue and fills are handled.
