# Limit

`FIX OrdType <40>=2`

A *Limit* order executes only at its limit price or better. It can match immediately if the price
crosses or touches the opposite best quote. Any unfilled quantity can rest on the book if the
time in force allows it.

## Use cases

Use a *Limit* order to control the execution price and, when appropriate, provide liquidity. Common uses
include market making, scaling into or out of a position at chosen levels, and targeting maker fees with
`post_only`. The order cannot fill worse than its limit price, but it may stay unfilled or fill only
partially.

## Example

**Example**: create a *Limit* order on the Binance Futures Crypto exchange to SELL 20 ETHUSDT-PERP Perpetual
Futures contracts. Set a limit price of 5000 USDT to act as a market maker.

```rust tab="Rust"
use nautilus_model::{
    enums::OrderSide,
    identifiers::InstrumentId,
    types::{Price, Quantity},
};

let order = self
    .order()
    .limit()
    .instrument_id(InstrumentId::from("ETHUSDT-PERP.BINANCE"))
    .order_side(OrderSide::Sell)
    .quantity(Quantity::from(20))
    .price(Price::from("5000.00"))
    .post_only(true) // optional (default false); time_in_force defaults to GTC
    .call();
```

```python tab="Python"
from nautilus_trader.model import InstrumentId
from nautilus_trader.model import LimitOrder
from nautilus_trader.model import OrderSide
from nautilus_trader.model import Price
from nautilus_trader.model import Quantity
from nautilus_trader.model import TimeInForce

order: LimitOrder = self.order_factory.limit(
    instrument_id=InstrumentId.from_str("ETHUSDT-PERP.BINANCE"),
    order_side=OrderSide.SELL,
    quantity=Quantity.from_int(20),
    price=Price.from_str("5_000.00"),
    time_in_force=TimeInForce.GTC,  # <-- optional (default GTC)
    expire_time=None,  # <-- optional (default None)
    post_only=True,  # <-- optional (default False)
    reduce_only=False,  # <-- optional (default False)
    display_qty=None,  # <-- optional (default None which indicates full display)
    tags=None,  # <-- optional (default None)
)
```

See the [`LimitOrder` API reference](/docs/python-api-latest/model/index.html#nautilus_trader.model.LimitOrder)
for further details.

## Related guides

- [Orders](index.md) - Order concepts, execution instructions, and the order factory.
- [Emulated orders](emulated.md) - Emulating *Limit* orders, released as *Market* orders on trigger.
- [Execution](../execution/) - How orders reach the venue and fills are handled.
