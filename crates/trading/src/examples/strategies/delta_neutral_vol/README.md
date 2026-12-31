# Delta-Neutral Volatility

`DeltaNeutralVol` tracks a short strangle and hedges its net delta with a perpetual. Start with the
[public market data tutorial](../../../../../../docs/tutorials/delta_neutral_options.md) for Bybit, Derive,
OKX, or Deribit. The four example nodes disable execution and entry by default. **The Rust builder and
Python constructor default to `enter_strangle=true`.** Set it to `false` to hedge existing positions
without selling new options.

## Strategy lifecycle

1. Match the hedge venue and settlement currency, the configured underlying, and the optional symbol filter.
   Subscribe to Black-Scholes Greeks for the nearest unexpired series and quotes for the hedge.
1. Every 10 seconds, check the venue and receipt timestamps and skip Greeks older than 10 seconds.
   If the series expires before selection, subscribe to the next matching series.
1. Select the out-of-the-money call and put closest to their signed delta targets. Wait if the call strike
   does not exceed the put strike. Unsubscribe from the other candidates.
1. Load cached open positions on both options and the configured perpetual, including external positions.
   The strategy keeps these strikes until it stops.
1. Subscribe to option quotes if entry is enabled. Wait for both legs to publish new Greeks. With both legs
   flat and no open or in-flight orders on them, price both limits before submitting either. One leg may
   fill alone. The strategy does not resubmit rejected or canceled entries during the same run.
1. On each selected Greeks update and timer tick, hedge if absolute delta exceeds the threshold and the
   strategy has no pending or open hedge order. The timer uses the last known deltas. At expiry, stop
   submitting new hedges.
1. On stop, unsubscribe and request cancellation of the strategy's outstanding orders. Positions stay open.

### Entry prices

- **IV mode** is the default. Orders carry `mark_iv - entry_iv_offset` under `iv_param_key`. The local
  limit price uses the positive ask or a Black-Scholes estimate at the entry IV.
- **Premium mode** applies `entry_premium_offset_ticks` to the ask or an estimate based on ask IV or
  mark IV. Orders carry no IV parameter.

The model uses zero rates and converts inverse premiums to the underlying currency. The strategy rounds
sell prices up to the tick grid, applies any premium offset, and waits if either price is nonpositive.

### Exposure

```text
option_delta = signed_quantity * multiplier * delta
hedge_delta_per_unit = multiplier                    (linear)
hedge_delta_per_unit = multiplier / midpoint         (inverse)
net_delta = call_delta + put_delta + signed_hedge_quantity * hedge_delta_per_unit
```

Positive net delta calls for selling the hedge. Negative net delta calls for buying it. Divide the
absolute exposure by the hedge delta per unit, round to the nearest size increment, and skip zero or
below-minimum orders. Inverse hedging requires a positive two-sided quote.

After loading positions, the strategy tracks its own fills. On `OrderFillVoided` it adjusts the corresponding
position by the change in the cached order's filled quantity, excluding fills recorded after the void
until their callbacks run. Later external fills do not update these balances.

Use a dedicated account. Restarting can select different options and leave previous legs outside the hedge.
The strategy does not roll or unwind positions. Short gamma, volatility changes, stale data, and limited
liquidity can cause losses even when the measured delta is near zero.

## Configuration

The table lists the strategy builder defaults. Use a positive timer interval and a finite, nonnegative
delta threshold. Entry requires a positive quantity per leg.
Bybit sets `iv_param_key` to `"order_iv"`. Derive and Deribit set `entry_premium_offset_ticks` to one.
OKX uses a threshold of 0.005 BTC and disables hyphens in client order IDs. On OKX, use a dedicated
node or request only Black-Scholes Greeks on the first subscription for each shared instrument.
Price-adjusted updates can overwrite Black-Scholes Greeks in the shared cache.

| Parameter                    | Type             | Default    | Description                                  |
| ---------------------------- | ---------------- | ---------- | -------------------------------------------- |
| `option_family`              | `String`         | *required* | Underlying code, e.g. `BTC`.                 |
| `hedge_instrument_id`        | `InstrumentId`   | *required* | Perpetual instrument.                        |
| `client_id`                  | `ClientId`       | *required* | Data and execution client.                   |
| `target_call_delta`          | `f64`            | `0.20`     | Target call delta.                           |
| `target_put_delta`           | `f64`            | `-0.20`    | Target put delta.                            |
| `contracts`                  | `u64`            | `1`        | Option quantity per leg.                     |
| `rehedge_delta_threshold`    | `f64`            | `0.5`      | Absolute delta in underlying units.          |
| `rehedge_interval_secs`      | `u64`            | `30`       | Periodic check interval in seconds.          |
| `expiry_filter`              | `Option<String>` | `None`     | Substring of the instrument symbol.          |
| `enter_strangle`             | `bool`           | `true`     | Submit new option orders when flat.          |
| `entry_iv_offset`            | `f64`            | `0.0`      | IV to subtract, e.g. `0.02` for two points.  |
| `entry_time_in_force`        | `TimeInForce`    | `Gtc`      | Entry order time in force.                   |
| `entry_premium_offset_ticks` | `Option<i32>`    | `None`     | Set for premium entry without IV params.     |
| `iv_param_key`               | `String`         | `"px_vol"` | OKX uses `px_vol` and Bybit uses `order_iv`. |

`base` carries `StrategyConfig`. Its default strategy ID is `DELTA_NEUTRAL_VOL-001` and its order ID tag
is `001`. Use distinct IDs and tags for multiple instances. In Rust, set `base.use_uuid_client_order_ids`
to `true` to avoid generated client order ID collisions across restarts.

## Rust usage

Load BTC options and linear products on the Bybit node. These examples target 25-delta options and
check a 0.3 BTC threshold every 15 seconds and on Greeks updates. They leave entry off. Existing
exposure can still trigger hedges if the node has an execution client. The quantity and IV offset apply
only if you enable entry.

The examples use the nearest expiry. To target a specific date, replace `None` with a live symbol
substring. For the captured Bybit sample, use `Some("15DEC26".to_string())` in Rust or `"15DEC26"` in Python.

```rust
use nautilus_model::identifiers::{ClientId, InstrumentId};
use nautilus_trading::examples::strategies::delta_neutral_vol::{
    DeltaNeutralVol, DeltaNeutralVolConfig,
};

let config = DeltaNeutralVolConfig::builder()
    .option_family("BTC".to_string())
    .hedge_instrument_id(InstrumentId::from("BTCUSDT-LINEAR.BYBIT"))
    .client_id(ClientId::new("BYBIT"))
    .target_call_delta(0.25)
    .target_put_delta(-0.25)
    .contracts(5)
    .rehedge_delta_threshold(0.3)
    .rehedge_interval_secs(15)
    .maybe_expiry_filter(None)
    .enter_strangle(false)
    .entry_iv_offset(0.02)
    .iv_param_key("order_iv".to_string())
    .build();

node.add_strategy(DeltaNeutralVol::new(config))?;
```

## Python usage (v2)

Construct the strategy from the equivalent configuration and pass it to `add_strategy` on a
`LiveNode` or `BacktestEngine`.
The strategy runs in Rust.

```python
from nautilus_trader.model import ClientId
from nautilus_trader.model import InstrumentId
from nautilus_trader.trading import DeltaNeutralVol
from nautilus_trader.trading import DeltaNeutralVolConfig

config = DeltaNeutralVolConfig(
    option_family="BTC",
    hedge_instrument_id=InstrumentId.from_str("BTCUSDT-LINEAR.BYBIT"),
    client_id=ClientId("BYBIT"),
    target_call_delta=0.25,
    target_put_delta=-0.25,
    contracts=5,
    rehedge_delta_threshold=0.3,
    rehedge_interval_secs=15,
    expiry_filter=None,
    enter_strangle=False,
    entry_iv_offset=0.02,
    iv_param_key="order_iv",
)

node.add_strategy(DeltaNeutralVol(config))
```
