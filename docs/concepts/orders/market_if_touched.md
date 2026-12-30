# Market-If-Touched

`FIX OrdType <40>=J` (Market If Touched)

A *Market-If-Touched* order releases a *Market* order when its trigger price is reached. Traders often use it
to enter on a pullback or take profit. A take-profit order sells against a LONG position or buys against a
SHORT position.

## Use cases

Use a *Market-If-Touched* order to prioritize execution when a target price is touched. It triggers in the
opposite market direction from a stop order, such as buying below or selling above the current market. The
touch price is not a guaranteed fill price, and the released *Market* order can slip, be rejected, or stay
unfilled.

## Example

**Example**: create a *Market-If-Touched* order on the Binance Futures exchange to SELL 10 ETHUSDT-PERP
Perpetual Futures contracts. Set a trigger price of 10,000 USDT and keep the order active until further
notice.

```rust tab="Rust"
use nautilus_model::{
    enums::{OrderSide, TriggerType},
    identifiers::InstrumentId,
    types::{Price, Quantity},
};
use ustr::Ustr;

let order = self
    .order()
    .market_if_touched()
    .instrument_id(InstrumentId::from("ETHUSDT-PERP.BINANCE"))
    .order_side(OrderSide::Sell)
    .quantity(Quantity::from(10))
    .trigger_price(Price::from("10000.00"))
    .trigger_type(TriggerType::LastPrice) // optional (default DEFAULT); time_in_force defaults to GTC
    .tags(vec![Ustr::from("ENTRY")])      // optional (default None)
    .call();
```

```python tab="Python"
from nautilus_trader.model import InstrumentId
from nautilus_trader.model import MarketIfTouchedOrder
from nautilus_trader.model import OrderSide
from nautilus_trader.model import Price
from nautilus_trader.model import Quantity
from nautilus_trader.model import TimeInForce
from nautilus_trader.model import TriggerType

order: MarketIfTouchedOrder = self.order_factory.market_if_touched(
    instrument_id=InstrumentId.from_str("ETHUSDT-PERP.BINANCE"),
    order_side=OrderSide.SELL,
    quantity=Quantity.from_int(10),
    trigger_price=Price.from_str("10_000.00"),
    trigger_type=TriggerType.LAST_PRICE,  # <-- optional (default DEFAULT)
    time_in_force=TimeInForce.GTC,  # <-- optional (default GTC)
    expire_time=None,  # <-- optional (default None)
    reduce_only=False,  # <-- optional (default False)
    tags=["ENTRY"],  # <-- optional (default None)
)
```

See the
[`MarketIfTouchedOrder` API reference](/docs/python-api-latest/model/index.html#nautilus_trader.model.MarketIfTouchedOrder)
for further details.

## Related guides

- [Orders](index.md#trigger-type) - Trigger types and other execution instructions.
- [Emulated orders](emulated.md) - Emulating conditional orders on venues without native support.
- [Execution](../execution/) - How orders reach the venue and fills are handled.
