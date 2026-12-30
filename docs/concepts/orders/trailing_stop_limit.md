# Trailing-Stop-Limit

`FIX OrdType <40>=4` (Stop Limit) + trailing peg

A *Trailing-Stop-Limit* order keeps its stop trigger a fixed offset from the specified market price
as the market moves favorably. It releases a *Limit* order when triggered, and the limit price also
updates with the market until then.

## Use cases

Use a *Trailing-Stop-Limit* order for dynamic trailing protection with a worst acceptable fill
price. As with a *Stop-Limit*, the released *Limit* order may not fill during a fast reversal and can
leave the position open.

## Example

**Example**: create a *Trailing-Stop-Limit* order on the Currenex FX ECN to BUY 1,250,000 AUD using USD. It
starts at a limit price of 0.71000 USD and activates at 0.72000 USD. It then trails at a stop offset of
0.00100 USD from the current ask price. The order stays active until further notice.

```rust tab="Rust"
use nautilus_model::{
    enums::{OrderSide, TriggerType},
    identifiers::InstrumentId,
    types::{Price, Quantity},
};
use rust_decimal_macros::dec;
use ustr::Ustr;

let order = self
    .order()
    .trailing_stop_limit()
    .instrument_id(InstrumentId::from("AUD/USD.CURRENEX"))
    .order_side(OrderSide::Buy)
    .quantity(Quantity::from(1_250_000))
    .limit_offset(dec!(0.00050))
    .trailing_offset(dec!(0.00100))
    .price(Price::from("0.71000"))            // optional
    .activation_price(Price::from("0.72000")) // optional
    .trigger_type(TriggerType::BidAsk)        // optional (default DEFAULT)
    .reduce_only(true)                        // optional (default false)
    .tags(vec![Ustr::from("TRAILING_STOP")])  // optional (default None)
    .call();
```

```python tab="Python"
from decimal import Decimal

from nautilus_trader.model import InstrumentId
from nautilus_trader.model import OrderSide
from nautilus_trader.model import Price
from nautilus_trader.model import Quantity
from nautilus_trader.model import TimeInForce
from nautilus_trader.model import TrailingOffsetType
from nautilus_trader.model import TrailingStopLimitOrder
from nautilus_trader.model import TriggerType

order: TrailingStopLimitOrder = self.order_factory.trailing_stop_limit(
    instrument_id=InstrumentId.from_str("AUD/USD.CURRENEX"),
    order_side=OrderSide.BUY,
    quantity=Quantity.from_int(1_250_000),
    price=Price.from_str("0.71000"),
    activation_price=Price.from_str("0.72000"),
    trigger_type=TriggerType.BID_ASK,  # <-- optional (default DEFAULT)
    limit_offset=Decimal("0.00050"),
    trailing_offset=Decimal("0.00100"),
    trailing_offset_type=TrailingOffsetType.PRICE,
    time_in_force=TimeInForce.GTC,  # <-- optional (default GTC)
    expire_time=None,  # <-- optional (default None)
    reduce_only=True,  # <-- optional (default False)
    tags=["TRAILING_STOP"],  # <-- optional (default None)
)
```

:::info
If both `activation_price` and `trigger_price` are omitted, the order activates immediately at the current
market. On the first update, its trigger price materializes from `trailing_offset`.
:::

See the
[`TrailingStopLimitOrder` API reference](/docs/python-api-latest/model/index.html#nautilus_trader.model.TrailingStopLimitOrder)
for further details.

## Related guides

- [Orders](index.md#trailing-offset-type) - Trigger and trailing offset types.
- [Emulated orders](emulated.md) - Emulating trailing stops on venues without native support.
- [Execution](../execution/) - How orders reach the venue and fills are handled.
